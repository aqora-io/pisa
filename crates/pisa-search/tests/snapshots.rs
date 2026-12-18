//! Searches snapshot declarations next to a small bundle in Qdrant: the
//! catalog is a database written as workers write it (SQLite in memory, or
//! the PostgreSQL at `PISA_TEST_DATABASE_URL` when that is set), an indexer
//! mirrors it into Qdrant, and the LLM and the embedder are mock servers.
//! Needs a Qdrant at `PISA_TEST_QDRANT_URL`; without one, every test is
//! skipped.
//!
//! The embedder's blocking HTTP client can't be made or dropped on the
//! runtime's threads, so every test shares one, [`Setup::embedder`], and
//! ends with [`Setup::done`].

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use pisa_db::catalog::{Catalog, Module, ModuleMeta, NewEntry, SnapshotDecl, SnapshotDecls};
use pisa_db::db::Db;
use pisa_db::references::{Kept, References};
use pisa_protocol::api::{CheckResult, Declaration, ProofStatus, Replacement, Replaces};
use pisa_protocol::search::{Hit, Query, QueryResult, Reference, SnapshotScope};
use pisa_protocol::verify::ReportedDeclaration;
use pisa_protocol::version::Versions;
use pisa_search::anthropic::Client;
use pisa_search::corpus::{Corpus, Decl, Manifest};
use pisa_search::dense::{self, Embedder};
use pisa_search::engine::{Engine, Lanes};
use pisa_search::indexer::{Describe, Described, Indexer};
use pisa_search::informalize::Config;
use pisa_search::llm::Llm;
use pisa_search::qdrant::Qdrant;
use pisa_search::query_describer::{NOT_DESCRIBED, QueryDescriber};
use pisa_search::symbols::{self, Symbols};
use pisa_search::{index, load, points, references};
use serde_json::{Value, json};
use tokio::task::JoinHandle;

const MODEL: &str = "words@test";
/// Short leases, so that handovers happen within a test.
const TTL: Duration = Duration::from_secs(3);

/// A bag-of-words vector: texts that share words are near.
fn embed(text: &str) -> Vec<f32> {
    let mut v = vec![0.0f32; dense::DIMS];
    for word in text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() > 2)
    {
        let h = word
            .to_lowercase()
            .bytes()
            .fold(7u64, |h, b| h.wrapping_mul(31).wrapping_add(u64::from(b)));
        v[(h % dense::DIMS as u64) as usize] += 1.0;
    }
    v[0] += 0.01;
    dense::truncate_normalize(v)
}

#[derive(Default)]
struct Mocks {
    /// Descriptions asked for.
    llm_calls: AtomicUsize,
    /// Descriptions judged.
    judge_calls: AtomicUsize,
    embed_calls: AtomicUsize,
    /// How long each embedding request takes.
    embed_delay_ms: AtomicU64,
    /// How many of the coming embedding requests fail.
    embed_failures: AtomicUsize,
    /// Each embedding request's inputs.
    embedded: Mutex<Vec<Vec<String>>>,
    /// Embedding requests answered, failed ones too.
    embed_answered: AtomicUsize,
    /// Queries asked to be described, and answered.
    query_calls: AtomicUsize,
    query_answered: AtomicUsize,
    query_delay_ms: AtomicU64,
    /// How many of the coming query descriptions fail.
    query_failures: AtomicUsize,
}

/// What the mock model says every formal query means.
const DESCRIBED: &str = "Twice a natural number is that number added to itself.";

async fn messages(
    State(mocks): State<Arc<Mocks>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, StatusCode> {
    let prompt = body["messages"][0]["content"].as_str().unwrap_or_default();
    let name = prompt
        .lines()
        .find_map(|l| l.strip_prefix("name: "))
        .unwrap_or_default();
    let properties = &body["output_config"]["format"]["schema"]["properties"];
    let judging = properties.get("missing").is_some();
    let out = if properties.get("description").is_some() {
        mocks.query_calls.fetch_add(1, Ordering::SeqCst);
        let delay = mocks.query_delay_ms.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(delay)).await;
        mocks.query_answered.fetch_add(1, Ordering::SeqCst);
        let fail = (mocks.query_failures)
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok();
        if fail {
            return Err(StatusCode::BAD_REQUEST);
        }
        json!({"description": DESCRIBED})
    } else if judging {
        mocks.judge_calls.fetch_add(1, Ordering::SeqCst);
        json!({"missing": []})
    } else {
        mocks.llm_calls.fetch_add(1, Ordering::SeqCst);
        json!({
        "informal_name": format!("Twice {name}"),
        "statement_nl": "Multiplying a natural number by two gives the number added to itself.",
        "statement_latex": "2n = n + n",
        "aliases": [],
        "synthetic_queries": [],
        })
    };
    Ok(Json(json!({
        "model": body["model"],
        "stop_reason": "end_turn",
        "content": [{"type": "text", "text": out.to_string()}],
        "usage": {"input_tokens": 10, "output_tokens": 10},
    })))
}

async fn tei(
    State(mocks): State<Arc<Mocks>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, StatusCode> {
    mocks.embed_calls.fetch_add(1, Ordering::SeqCst);
    let inputs: Vec<String> = body["inputs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t.as_str().unwrap().to_string())
        .collect();
    mocks.embedded.lock().unwrap().push(inputs.clone());
    let fail = mocks
        .embed_failures
        .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
        .is_ok();
    let delay = mocks.embed_delay_ms.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(delay)).await;
    mocks.embed_answered.fetch_add(1, Ordering::SeqCst);
    if fail {
        return Err(StatusCode::INTERNAL_SERVER_ERROR);
    }
    let vectors: Vec<Vec<f32>> = inputs.iter().map(|t| embed(t)).collect();
    Ok(Json(json!(vectors)))
}

fn base_decl(name: &str, signature: &str, doc: &str) -> Decl {
    Decl {
        name: name.into(),
        kind: "theorem".into(),
        module: "Mathlib.Fixture".into(),
        library: "Mathlib".into(),
        signature: signature.into(),
        type_pp_full: signature.into(),
        type_refs: vec!["Nat".into()],
        docstring: Some(doc.into()),
        ..Default::default()
    }
}

struct Setup {
    q: Qdrant,
    env_id: String,
    db: Db,
    /// The catalog's version: the test's own on PostgreSQL, which tests
    /// share.
    version: String,
    catalog: Catalog,
    mocks: Arc<Mocks>,
    url: String,
    embedder: Embedder,
    tasks: Vec<JoinHandle<()>>,
    _dir: tempfile::TempDir,
}

/// Mock servers, and a bundle of two Mathlib theorems with vectors from
/// [`embed`] loaded into collections of the test's own; `None` without a
/// Qdrant.
async fn setup() -> Option<Setup> {
    let Ok(qdrant) = std::env::var("PISA_TEST_QDRANT_URL") else {
        eprintln!("skipped: PISA_TEST_QDRANT_URL is unset");
        return None;
    };
    let mocks = Arc::new(Mocks::default());
    let app = axum::Router::new()
        .route("/v1/messages", axum::routing::post(messages))
        .route("/embed", axum::routing::post(tei))
        .with_state(mocks.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    static N: AtomicUsize = AtomicUsize::new(0);
    let env_id = format!(
        "snaptest-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    );
    let mut decls = vec![
        base_decl(
            "Nat.add_comm",
            "Nat.add_comm (n m : ℕ) : n + m = m + n",
            "Addition of natural numbers is commutative.",
        ),
        base_decl(
            "Nat.mul_one",
            "Nat.mul_one (n : ℕ) : n * 1 = n",
            "Multiplying by one leaves a number unchanged.",
        ),
    ];
    decls.sort_by(|a, b| a.name.cmp(&b.name));
    let corpus = Corpus {
        manifest: Manifest {
            env_id: env_id.clone(),
            decls: decls.len(),
            libraries: BTreeMap::from([("Mathlib".into(), decls.len())]),
            sources: Default::default(),
        },
        decls,
        modules: Vec::new(),
    };
    let vectors: HashMap<String, Vec<f32>> = corpus
        .decls
        .iter()
        .map(|d| (d.name.clone(), embed(&dense::document_view(d, None))))
        .collect();
    let dir = tempfile::tempdir().unwrap();
    index::build(
        &corpus,
        &HashMap::new(),
        Some((MODEL, &vectors)),
        dir.path(),
    )
    .unwrap();
    let q = Qdrant::new(&qdrant, None).unwrap();
    load::load(dir.path(), &q, 1, 1.0).await.unwrap();
    let (db, version) = match std::env::var("PISA_TEST_DATABASE_URL") {
        Ok(url) => (Db::connect(Some(&url)).await.unwrap(), env_id.clone()),
        Err(_) => (Db::memory().await, "v".to_string()),
    };
    let tei = url.clone();
    let embedder = tokio::task::spawn_blocking(move || Embedder::parse(&tei).unwrap());
    Some(Setup {
        q,
        env_id,
        catalog: Catalog::new(db.clone(), version.clone()),
        db,
        version,
        mocks,
        embedder: embedder.await.unwrap(),
        url,
        tasks: Vec::new(),
        _dir: dir,
    })
}

impl Setup {
    /// An engine that searches snapshots too.
    async fn engine(&self) -> Arc<Engine> {
        Arc::new(self.open().await)
    }

    /// [`Setup::engine`], for a test to adjust first.
    async fn open(&self) -> Engine {
        let symbols = Symbols::parse(symbols::DEFAULT).unwrap();
        let embedder = Some(self.embedder.clone());
        let mut e = Engine::open(self.q.clone(), &self.env_id, symbols, embedder)
            .await
            .unwrap();
        e.snapshots = Some(self.version.clone());
        e
    }

    /// [`Setup::open`], describing formal queries with the mock model.
    async fn describing(&self) -> Engine {
        let mut e = self.open().await;
        let llm = Llm::Anthropic(Client::new(&self.url, "key".into()));
        e.query_describer = Some(QueryDescriber::new(llm, "claude-haiku-5-5"));
        e
    }

    /// The text of the last query embedded, without the instruction.
    fn last_embedded(&self) -> String {
        let embedded = self.mocks.embedded.lock().unwrap();
        let last = embedded
            .last()
            .and_then(|b| b.last())
            .expect("something embedded");
        last.strip_prefix(dense::QUERY_INSTRUCTION)
            .expect("a query")
            .to_string()
    }

    /// Waits until the embedder has answered `n` requests.
    async fn answered(&self, n: usize) {
        until_true(async || self.mocks.embed_answered.load(Ordering::SeqCst) >= n).await;
    }

    fn how(&self, llm: bool) -> Describe {
        Describe {
            llm: llm.then(|| {
                (
                    Llm::Anthropic(Client::new(&self.url, "key".into())),
                    Config {
                        model: "claude-haiku-5-5".into(),
                        effort: "low".into(),
                        max_tokens: 1000,
                        concurrency: 2,
                    },
                )
            }),
            embedder: Some(self.embedder.clone()),
        }
    }

    /// Starts an indexer for `engine`; returns its task's index.
    fn index(&mut self, engine: &Arc<Engine>, llm: bool) -> usize {
        let indexer = Indexer::new(
            engine.clone(),
            self.db.clone(),
            self.version.clone(),
            self.how(llm),
            2,
            TTL,
        );
        self.tasks.push(tokio::spawn(indexer.run()));
        self.tasks.len() - 1
    }

    /// Stops the tasks, drops what may hold blocking clients off the async
    /// threads, and drops the test's collections.
    async fn done<T: Send + 'static>(self, keep: T) {
        for task in &self.tasks {
            task.abort();
        }
        for task in self.tasks {
            let _ = task.await;
        }
        for c in [
            points::collection(&self.env_id),
            points::entries_collection(&self.env_id),
        ] {
            self.q.drop(&c).await.unwrap();
        }
        let (embedder, keep) = (self.embedder, keep);
        tokio::task::spawn_blocking(move || drop((embedder, keep)))
            .await
            .unwrap();
    }
}

/// Module `id`, whose check found `found`.
fn meta(id: &str, found: Vec<Declaration>) -> ModuleMeta {
    ModuleMeta {
        imports: Vec::new(),
        modules: vec![Module {
            id: id.into(),
            build: "b".into(),
            files: Vec::new(),
        }],
        header: format!("import Mathlib\nimport PisaSnap.s{id}"),
        code: String::new(),
        status: found
            .iter()
            .map(|d| d.status)
            .max()
            .unwrap_or(ProofStatus::Proved),
        verified: false,
        macros: false,
        result: CheckResult {
            declarations: found,
            ..Default::default()
        },
        created: 0,
    }
}

/// A theorem of a module's check, with `axioms`, which make it `status`.
fn checked(name: &str, axioms: &[&str], status: ProofStatus) -> Declaration {
    let reported = ReportedDeclaration {
        name: name.into(),
        kind: "theorem".into(),
        axioms: axioms.iter().map(|a| a.to_string()).collect(),
        ..Default::default()
    };
    reported.with_status(status)
}

fn snapshot_decl(name: &str, signature: &str, doc: &str) -> SnapshotDecl {
    SnapshotDecl {
        name: name.into(),
        kind: "theorem".into(),
        signature: signature.into(),
        type_pp_full: signature.into(),
        type_explicit: None,
        type_refs: vec!["Nat".into(), "double".into()],
        value_refs: Vec::new(),
        docstring: Some(doc.into()),
        deprecated_to: None,
        value: None,
        private: false,
        error: None,
        uses_sorry: false,
        status: ProofStatus::Proved,
    }
}

fn labelled(labels: &[(&str, &str)]) -> NewEntry {
    NewEntry {
        labels: labels
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        key: None,
        replaces: None,
        replacement: None,
        fork: false,
        holes: Vec::new(),
        amends: None,
        refutes: None,
        name: None,
        source: None,
        runs: Vec::new(),
    }
}

/// Stores module `id` with `decls`, which its check proved, and an entry
/// with `labels`, as a worker does; returns the entry.
async fn create(
    catalog: &Catalog,
    id: &str,
    decls: Vec<SnapshotDecl>,
    labels: &[(&str, &str)],
) -> String {
    let proved = decls
        .iter()
        .map(|d| checked(&d.name, &[], ProofStatus::Proved))
        .collect();
    create_checked(catalog, id, decls, proved, labels).await
}

/// [`create`], with what the module's check found, `found`.
async fn create_checked(
    catalog: &Catalog,
    id: &str,
    decls: Vec<SnapshotDecl>,
    found: Vec<Declaration>,
    labels: &[(&str, &str)],
) -> String {
    let m = meta(id, found);
    let decls = SnapshotDecls::new(&m, decls);
    let (e, _, _) = catalog
        .commit(id, &m, Some(&decls), labelled(labels))
        .await
        .unwrap();
    e
}

/// [`create`], replacing entry `replaced`, whose declarations `decls` keeps.
async fn replace(
    catalog: &Catalog,
    id: &str,
    decls: Vec<SnapshotDecl>,
    labels: &[(&str, &str)],
    replaced: &str,
) -> String {
    let proved = decls
        .iter()
        .map(|d| checked(&d.name, &[], ProofStatus::Proved))
        .collect();
    let m = meta(id, proved);
    let decls = SnapshotDecls::new(&m, decls);
    let entry = NewEntry {
        replaces: Some(Replaces {
            snapshot_id: replaced.into(),
            allow: None,
        }),
        replacement: Some(Replacement::default()),
        ..labelled(labels)
    };
    let (e, _, _) = catalog.commit(id, &m, Some(&decls), entry).await.unwrap();
    e
}

fn doubling() -> Vec<SnapshotDecl> {
    vec![snapshot_decl(
        "double_eq",
        "double_eq (n : ℕ) : double n = n + n",
        "Doubling a number adds it to itself.",
    )]
}

fn labels(pairs: &[(&str, &str)]) -> SnapshotScope {
    SnapshotScope::Labels(
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
    )
}

async fn search(e: &Engine, q: Query) -> Vec<Hit> {
    e.search(&q).await.unwrap().hits
}

async fn result(e: &Engine, q: &Query) -> QueryResult {
    e.search(q).await.unwrap()
}

/// Whether `r` came from every lane.
fn complete(r: &QueryResult) -> bool {
    r.warnings.is_empty() && !r.dense_pending
}

fn about_doubling(snapshots: SnapshotScope) -> Query {
    Query {
        description: Some("doubling a number adds it to itself".into()),
        snapshots,
        ..Default::default()
    }
}

fn names(hits: &[Hit]) -> Vec<&str> {
    hits.iter().map(|h| h.name.as_str()).collect()
}

/// Waits until `f` holds of the hits for `q`.
async fn until(e: &Engine, q: Query, f: impl Fn(&[Hit]) -> bool) -> Vec<Hit> {
    for _ in 0..200 {
        let hits = search(e, q.clone()).await;
        if f(&hits) {
            return hits;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("never matched; last: {:?}", names(&search(e, q).await));
}

/// Waits until `f` holds.
async fn until_true(f: impl AsyncFn() -> bool) {
    for _ in 0..200 {
        if f().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("never happened");
}

fn has(hits: &[Hit], name: &str) -> bool {
    hits.iter().any(|h| h.name == name)
}

/// The modules of the hits for `double_eq`, in order.
fn doubling_modules(hits: &[Hit]) -> Vec<&str> {
    let mut modules: Vec<&str> = hits
        .iter()
        .filter(|h| h.name == "double_eq")
        .map(|h| h.module.as_str())
        .collect();
    modules.sort();
    modules
}

/// The `snapshot_ids` of the hit for `double_eq` of module `m`.
fn ids_on<'a>(hits: &'a [Hit], m: &str) -> &'a [String] {
    let hit = hits.iter().find(|h| h.name == "double_eq" && h.module == m);
    &hit.unwrap_or_else(|| panic!("no hit on {m}")).snapshot_ids
}

/// Waits until the indexer has applied what the catalog has logged so far,
/// which it applies in order: until module `m`, created now, is found.
async fn caught_up(catalog: &Catalog, e: &Engine, m: &str) {
    let halving = vec![snapshot_decl(
        "halve_eq",
        "halve_eq (n : ℕ) : halve (2 * n) = n",
        "Halving undoes doubling.",
    )];
    create(catalog, m, halving, &[]).await;
    let q = Query {
        name: Some("halve_eq".into()),
        ..about_doubling(SnapshotScope::All)
    };
    let module = format!("PisaSnap.s{m}");
    until(e, q, |h| h.iter().any(|h| h.module == module)).await;
}

/// Module `m`'s stored record for declaration `name`.
async fn described(catalog: &Catalog, m: &str, name: &str) -> Option<Described> {
    let records = catalog.described(m).await.unwrap();
    let (_, record) = records.into_iter().find(|(n, _)| n == name)?;
    Some(serde_json::from_value(record).unwrap())
}

#[tokio::test(flavor = "multi_thread")]
async fn snapshots_are_searched_by_scope() {
    let Some(mut s) = setup().await else { return };
    let entry = create(&s.catalog, "a1", doubling(), &[("run", "1")]).await;
    let e = s.engine().await;
    s.index(&e, false);

    // Indexed, and embedded, so the dense lane ranks it first.
    until_true(async || {
        described(&s.catalog, "a1", "double_eq")
            .await
            .is_some_and(|r| r.vector.is_some())
    })
    .await;
    let hits = until(&e, about_doubling(SnapshotScope::All), |hits| {
        hits.first().is_some_and(|h| h.name == "double_eq")
    })
    .await;
    let hit = &hits[0];
    assert_eq!(hit.library, "PisaSnap");
    assert_eq!(hit.module, "PisaSnap.sa1");
    assert_eq!(
        hit.flags.imports.as_deref(),
        Some("import Mathlib\nimport PisaSnap.sa1")
    );
    assert!(hit.text.contains("import PisaSnap.sa1"), "{}", hit.text);
    assert_eq!(hit.snapshot_ids, [format!("{}~{entry}", s.version)]);
    assert_eq!(
        (hit.status, hit.verified),
        (Some(ProofStatus::Proved), Some(false))
    );

    let hits = search(&e, about_doubling(labels(&[("run", "1")]))).await;
    assert_eq!(hits[0].name, "double_eq");
    for scope in [
        SnapshotScope::None,
        labels(&[("run", "2")]),
        labels(&[("run", "1"), ("x", "y")]),
    ] {
        let hits = search(&e, about_doubling(scope.clone())).await;
        assert!(!has(&hits, "double_eq"), "{scope:?}: {:?}", names(&hits));
        assert!(hits.iter().all(|h| h.verified.is_none()));
    }

    // By name, exactly or misspelled, within the scope only.
    let by_name = |name: &str, scope| Query {
        name: Some(name.into()),
        snapshots: scope,
        ..Default::default()
    };
    let exact = search(&e, by_name("double_eq", SnapshotScope::All)).await;
    assert_eq!(exact[0].name, "double_eq");
    let misspelled = search(&e, by_name("doubel_eq", SnapshotScope::All)).await;
    assert_eq!(misspelled[0].name, "double_eq");
    let none = search(&e, by_name("double_eq", SnapshotScope::None)).await;
    assert!(!has(&none, "double_eq"));
    s.done(e).await;
}

/// Resolving a name finds a snapshot declaration only when asked to search
/// snapshots, and within the scope asked for, as search does: a name that
/// exists only in a snapshot is otherwise missing, with library suggestions.
#[tokio::test(flavor = "multi_thread")]
async fn snapshot_names_resolve_by_scope() {
    let Some(mut s) = setup().await else { return };
    create(&s.catalog, "a1", doubling(), &[("run", "1")]).await;
    let e = s.engine().await;
    s.index(&e, false);
    let names = ["double_eq".to_string(), "doubel_eq".to_string()];
    until_true(async || e.resolve(&names, &SnapshotScope::All).await.unwrap()[0].exists).await;

    let r = e.resolve(&names, &SnapshotScope::All).await.unwrap();
    assert_eq!(
        r[0].imports.as_deref(),
        Some("import Mathlib\nimport PisaSnap.sa1"),
        "{r:?}"
    );
    assert!(!r[1].exists, "{r:?}");
    assert_eq!(r[1].suggestions[0].name, "double_eq", "{r:?}");
    let r = e.resolve(&names, &labels(&[("run", "1")])).await.unwrap();
    assert!(r[0].exists, "{r:?}");

    for scope in [SnapshotScope::None, labels(&[("run", "2")])] {
        let r = e.resolve(&names, &scope).await.unwrap();
        assert!(!r[0].exists, "{scope:?}: {r:?}");
        assert!(
            r[1].suggestions.iter().all(|s| s.name != "double_eq"),
            "{scope:?}: {r:?}"
        );
    }
    s.done(e).await;
}

/// Within a scope with a read-only group, search, resolve and detail reach
/// what the group's labels reach, next to what the editable one does.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_only_group_is_searched_too() {
    use pisa_db::scope::{Scope, within};
    let Some(mut s) = setup().await else { return };
    let halving = vec![snapshot_decl(
        "halve_eq",
        "halve_eq (n : ℕ) : halve (2 * n) = n",
        "Halving undoes doubling.",
    )];
    // A scope reaches a module by its id, which is 32 hexadecimal digits.
    let (public, private) = ("b".repeat(32), "c".repeat(32));
    let labels = [("user", "b"), ("public", "true")];
    create(&s.catalog, &public, doubling(), &labels).await;
    create(&s.catalog, &private, halving, &labels[..1]).await;
    let e = s.engine().await;
    s.index(&e, false);
    let by_name = |name: &str| Query {
        name: Some(name.into()),
        snapshots: SnapshotScope::All,
        ..Default::default()
    };
    // Both are indexed, whoever asks.
    for name in ["double_eq", "halve_eq"] {
        until(&e, by_name(name), |hits| has(hits, name)).await;
    }
    let module = format!("PisaSnap.s{public}");
    let names = ["double_eq".to_string(), "halve_eq".to_string()];
    let reach = async |e: &Engine| {
        let hits = search(e, by_name("double_eq")).await;
        let private = search(e, by_name("halve_eq")).await;
        let r = e.resolve(&names, &SnapshotScope::All).await.unwrap();
        let d = e.detail("double_eq", Some(&module)).await.unwrap();
        (
            has(&hits, "double_eq"),
            has(&private, "halve_eq"),
            r[0].exists,
            r[1].exists,
            d.is_some_and(|d| d.module == module),
        )
    };
    let with_public = within(
        Scope::parse("user=a; readonly public=true").unwrap(),
        reach(&e),
    );
    assert_eq!(with_public.await, (true, false, true, false, true));
    let own_only = within(Scope::parse("user=a").unwrap(), reach(&e));
    assert_eq!(own_only.await, (false, false, false, false, false));
    s.done(e).await;
}

/// A hit has its own declaration's status: a proved theorem next to a
/// `sorry` reads `proved`.
#[tokio::test(flavor = "multi_thread")]
async fn a_hit_has_its_own_status() {
    let Some(mut s) = setup().await else { return };
    let mut decls = doubling();
    decls.push(snapshot_decl(
        "double_pos",
        "double_pos (n : ℕ) (h : 0 < n) : 0 < double n",
        "Doubling a positive number keeps it positive.",
    ));
    let found = vec![
        checked("double_eq", &[], ProofStatus::Proved),
        checked("double_pos", &["sorryAx"], ProofStatus::Sorry),
    ];
    create_checked(&s.catalog, "a1", decls, found, &[]).await;
    let e = s.engine().await;
    s.index(&e, false);

    // A sorried snapshot declaration is shown when searching snapshots.
    let by_name = |name: &str| Query {
        name: Some(name.into()),
        snapshots: SnapshotScope::All,
        ..Default::default()
    };
    for (name, status) in [
        ("double_eq", ProofStatus::Proved),
        ("double_pos", ProofStatus::Sorry),
    ] {
        let hits = until(&e, by_name(name), |hits| {
            hits.first().is_some_and(|h| h.name == name)
        })
        .await;
        assert_eq!(hits[0].module, "PisaSnap.sa1");
        assert_eq!(hits[0].status, Some(status), "{name}");
    }
    s.done(e).await;
}

/// A snapshot's definition carries the value its build printed.
#[tokio::test(flavor = "multi_thread")]
async fn a_snapshot_definition_carries_its_value() {
    let Some(mut s) = setup().await else { return };
    let mut decls = doubling();
    decls.push(SnapshotDecl {
        kind: "def".into(),
        value: Some("n + n".into()),
        ..snapshot_decl("double", "double (n : ℕ) : ℕ", "Twice a number.")
    });
    create(&s.catalog, "a1", decls, &[]).await;
    let e = s.engine().await;
    s.index(&e, false);
    let q = Query {
        name: Some("double".into()),
        snapshots: SnapshotScope::All,
        ..Default::default()
    };
    let hits = until(&e, q, |hits| has(hits, "double")).await;
    let double = hits.iter().find(|h| h.name == "double").unwrap();
    assert_eq!(double.value.as_deref(), Some("n + n"));
    let theorem = hits.iter().find(|h| h.name == "double_eq").unwrap();
    assert_eq!(theorem.value, None);
    s.done(e).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_snapshot_declaration_opens_by_its_module() {
    let Some(mut s) = setup().await else { return };
    create(&s.catalog, "a1", doubling(), &[]).await;
    let e = s.engine().await;
    s.index(&e, false);
    until(&e, about_doubling(SnapshotScope::All), |hits| {
        has(hits, "double_eq")
    })
    .await;

    let d = e.detail("double_eq", Some("PisaSnap.sa1")).await.unwrap();
    let d = d.expect("the snapshot's declaration");
    assert_eq!(
        (d.library.as_str(), d.module.as_str()),
        ("PisaSnap", "PisaSnap.sa1")
    );
    assert_eq!(d.signature, "double_eq (n : ℕ) : double n = n + n");
    // Without its module, a name is the bundle's only.
    assert!(e.detail("double_eq", None).await.unwrap().is_none());
    // The bundle's declarations open from a snapshot's too, as its
    // dependencies would.
    let d = e
        .detail("Nat.add_comm", Some("PisaSnap.sa1"))
        .await
        .unwrap();
    assert_eq!(d.unwrap().module, "Mathlib.Fixture");
    s.done(e).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn scopes_are_checked() {
    let Some(s) = setup().await else { return };
    let e = s.engine().await;
    let symbols = Symbols::parse(symbols::DEFAULT).unwrap();
    let plain = Engine::open(s.q.clone(), &s.env_id, symbols, None)
        .await
        .unwrap();
    let mut q = about_doubling(SnapshotScope::All);
    assert!(plain.check_filters(&mut q).is_err());
    assert!(e.check_filters(&mut q).is_ok());
    let mut q = about_doubling(SnapshotScope::Labels(BTreeMap::new()));
    assert!(e.check_filters(&mut q).unwrap_err().contains("\"all\""));
    let mut q = about_doubling(labels(&[("bad key", "v")]));
    assert!(e.check_filters(&mut q).is_err());

    // `PisaSnap` names the snapshots, which a scope must ask for.
    let mut q = Query {
        libraries: vec!["pisasnap".into()],
        ..about_doubling(SnapshotScope::None)
    };
    assert!(e.check_filters(&mut q).is_err());
    q.snapshots = SnapshotScope::All;
    e.check_filters(&mut q).unwrap();
    assert_eq!(q.libraries, ["PisaSnap"]);
    assert!(plain.check_filters(&mut q).is_err());
    s.done((e, plain)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn snapshots_only() {
    let Some(mut s) = setup().await else { return };
    create(&s.catalog, "a1", doubling(), &[]).await;
    let e = s.engine().await;
    s.index(&e, false);
    let q = Query {
        description: Some("addition of natural numbers".into()),
        libraries: vec!["PisaSnap".into()],
        ..about_doubling(SnapshotScope::All)
    };
    let hits = until(&e, q, |hits| !hits.is_empty()).await;
    assert!(
        hits.iter().all(|h| h.library == "PisaSnap"),
        "{:?}",
        names(&hits)
    );
    s.done(e).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_query_is_embedded_once() {
    let Some(s) = setup().await else { return };
    let e = s.engine().await;
    let before = s.mocks.embed_calls.load(Ordering::SeqCst);
    let q = about_doubling(SnapshotScope::None);
    let r = result(&e, &q).await;
    assert!(complete(&r), "{r:?}");
    // Other filters, the same text.
    search(&e, Query { limit: 3, ..q }).await;
    assert_eq!(s.mocks.embed_calls.load(Ordering::SeqCst), before + 1);
    s.done(e).await;
}

fn doubling_in_latex() -> Query {
    Query {
        latex: Some("2n = n + n".into()),
        ..Default::default()
    }
}

/// A formal query's dense lane embeds the model's description of it, then
/// the query; its result says nothing went wrong.
#[tokio::test(flavor = "multi_thread")]
async fn a_formal_query_is_described_before_it_is_embedded() {
    let Some(s) = setup().await else { return };
    let e = s.describing().await;
    let r = result(&e, &doubling_in_latex()).await;
    assert!(complete(&r), "{r:?}");
    assert_eq!(s.last_embedded(), format!("{DESCRIBED}\n2n = n + n"));
    assert_eq!(s.mocks.query_calls.load(Ordering::SeqCst), 1);
    // Asked again, it is described from memory.
    result(&e, &doubling_in_latex()).await;
    assert_eq!(s.mocks.query_calls.load(Ordering::SeqCst), 1);
    s.done(e).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_late_description_is_used_by_the_next_search() {
    let Some(s) = setup().await else { return };
    s.mocks.query_delay_ms.store(1000, Ordering::SeqCst);
    let mut e = s.describing().await;
    e.query_describer.as_mut().unwrap().wait = Duration::from_millis(300);
    let r = result(&e, &doubling_in_latex()).await;
    assert!(r.warnings[0].starts_with(NOT_DESCRIBED), "{r:?}");
    // As for a late embedding: asking again shortly includes it.
    assert!(r.dense_pending && !r.hits.is_empty(), "{r:?}");
    assert_eq!(s.last_embedded(), "2n = n + n");

    until_true(async || s.mocks.query_answered.load(Ordering::SeqCst) == 1).await;
    let r = result(&e, &doubling_in_latex()).await;
    assert!(complete(&r), "{r:?}");
    assert_eq!(s.last_embedded(), format!("{DESCRIBED}\n2n = n + n"));
    assert_eq!(s.mocks.query_calls.load(Ordering::SeqCst), 1);
    s.done(e).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_description_still_finds_hits() {
    let Some(s) = setup().await else { return };
    s.mocks.query_failures.store(1, Ordering::SeqCst);
    let e = s.describing().await;
    let r = result(&e, &doubling_in_latex()).await;
    assert!(r.warnings[0].starts_with(NOT_DESCRIBED), "{r:?}");
    assert!(!r.dense_pending, "{r:?}");
    assert!(!r.hits.is_empty(), "{r:?}");
    assert_eq!(s.last_embedded(), "2n = n + n");
    s.done(e).await;
}

/// Plain words, names, goals and queries that bring a description aren't
/// sent to the model; neither is anything when no model is set.
#[tokio::test(flavor = "multi_thread")]
async fn only_formal_queries_are_described() {
    let Some(s) = setup().await else { return };
    let e = s.describing().await;
    let queries = [
        about_doubling(SnapshotScope::None),
        Query {
            text: Some("adding a number to itself".into()),
            ..Default::default()
        },
        Query {
            text: Some("Nat.add_comm".into()),
            ..Default::default()
        },
        Query {
            goal: Some("n : ℕ\n⊢ 2 * n = n + n".into()),
            ..Default::default()
        },
        Query {
            description: Some("doubling a number".into()),
            ..doubling_in_latex()
        },
    ];
    for q in &queries {
        let r = result(&e, q).await;
        assert!(r.warnings.is_empty(), "{r:?}");
    }
    assert_eq!(s.mocks.query_calls.load(Ordering::SeqCst), 0);
    // Without the dense lane there is nothing to describe for.
    let only_lexical = Lanes {
        dense: false,
        ..Lanes::ALL
    };
    e.search_batch(&[doubling_in_latex()], only_lexical)
        .await
        .unwrap();
    let plain = s.open().await;
    result(&plain, &doubling_in_latex()).await;
    assert_eq!(s.mocks.query_calls.load(Ordering::SeqCst), 0);
    s.done((e, plain)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_slow_embedding_is_kept_for_the_next_search() {
    let Some(s) = setup().await else { return };
    s.mocks.embed_delay_ms.store(1000, Ordering::SeqCst);
    let mut e = s.open().await;
    e.embed_wait = Duration::from_millis(300);
    let q = about_doubling(SnapshotScope::None);

    let started = Instant::now();
    let r = result(&e, &q).await;
    assert!(started.elapsed() < Duration::from_millis(900));
    assert!(r.dense_pending);
    assert!(r.warnings[0].contains("still being embedded"), "{r:?}");

    s.answered(1).await;
    let r = result(&e, &q).await;
    assert!(complete(&r), "{r:?}");
    assert_eq!(s.mocks.embed_calls.load(Ordering::SeqCst), 1);
    s.done(e).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_abandoned_search_still_caches_its_vector() {
    let Some(s) = setup().await else { return };
    s.mocks.embed_delay_ms.store(500, Ordering::SeqCst);
    let e = s.engine().await;
    let q = about_doubling(SnapshotScope::None);
    // Dropped while it waits, as a server drops a request whose client left.
    let gone = tokio::time::timeout(Duration::from_millis(100), e.search(&q)).await;
    assert!(gone.is_err());

    s.answered(1).await;
    let r = result(&e, &q).await;
    assert!(complete(&r), "{r:?}");
    assert_eq!(s.mocks.embed_calls.load(Ordering::SeqCst), 1);
    s.done(e).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_searches_share_one_embedding() {
    let Some(s) = setup().await else { return };
    s.mocks.embed_delay_ms.store(1000, Ordering::SeqCst);
    let mut e = s.open().await;
    e.embed_wait = Duration::from_secs(3);
    let qs: Vec<Query> = (1..=5)
        .map(|limit| Query {
            limit,
            ..about_doubling(SnapshotScope::None)
        })
        .collect();
    let rs = futures::future::join_all(qs.iter().map(|q| e.search(q))).await;
    for r in rs {
        let r = r.unwrap();
        assert!(complete(&r), "{r:?}");
    }
    assert_eq!(s.mocks.embed_calls.load(Ordering::SeqCst), 1);

    // A text three times in one batch goes into its request once.
    let t = Query {
        description: Some("twice a number is the number plus itself".into()),
        ..Default::default()
    };
    let u = Query {
        description: Some("one is a unit for multiplication".into()),
        ..Default::default()
    };
    let batch = [t.clone(), t.clone(), t, u];
    let rs = e.search_batch(&batch, Lanes::ALL).await.unwrap();
    assert!(rs.iter().all(complete), "{rs:?}");
    assert_eq!(s.mocks.embed_calls.load(Ordering::SeqCst), 2);
    assert_eq!(s.mocks.embedded.lock().unwrap()[1].len(), 2);
    s.done(e).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_embedding_is_not_cached() {
    let Some(s) = setup().await else { return };
    s.mocks.embed_failures.store(1, Ordering::SeqCst);
    let e = s.engine().await;
    let q = about_doubling(SnapshotScope::None);
    let r = result(&e, &q).await;
    assert!(!r.dense_pending);
    assert!(
        r.warnings[0].starts_with("dense lane unavailable") && r.warnings[0].contains("500"),
        "{r:?}"
    );

    let r = result(&e, &q).await;
    assert!(complete(&r), "{r:?}");
    assert_eq!(s.mocks.embed_calls.load(Ordering::SeqCst), 2);
    s.done(e).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn too_many_embeddings_skip_the_dense_lane() {
    let Some(s) = setup().await else { return };
    s.mocks.embed_delay_ms.store(1000, Ordering::SeqCst);
    let mut e = s.open().await;
    e.embed_wait = Duration::from_millis(300);
    let qs: Vec<Query> = (0..33)
        .map(|i| Query {
            description: Some(format!("doubling number {i}")),
            ..Default::default()
        })
        .collect();
    let rs: Vec<QueryResult> = futures::future::join_all(qs.iter().map(|q| e.search(q)))
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect();
    let busy: Vec<usize> = (0..rs.len())
        .filter(|&i| rs[i].warnings.iter().any(|w| w.contains("already running")))
        .collect();
    assert_eq!(busy.len(), 1, "{rs:?}");
    assert!(!rs[busy[0]].dense_pending);
    assert_eq!(rs.iter().filter(|r| r.dense_pending).count(), 32);

    // Nothing was kept for the text left out, and the permits come back.
    s.answered(32).await;
    s.mocks.embed_delay_ms.store(0, Ordering::SeqCst);
    let left_out = &qs[busy[0]];
    until_true(async || complete(&result(&e, left_out).await)).await;
    assert_eq!(s.mocks.embed_calls.load(Ordering::SeqCst), 33);
    s.done(e).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn descriptions_and_vectors_are_made_once_and_kept() {
    let Some(mut s) = setup().await else { return };
    create(&s.catalog, "a1", doubling(), &[]).await;
    let e = s.engine().await;
    let first = s.index(&e, true);

    // Found by the description's words, which the docstring doesn't have.
    let q = Query {
        description: Some("twice a natural number".into()),
        ..about_doubling(SnapshotScope::All)
    };
    let hits = until(&e, q.clone(), |hits| {
        hits.first()
            .is_some_and(|h| h.title.as_deref() == Some("Twice double_eq"))
    })
    .await;
    assert_eq!(hits[0].name, "double_eq");
    until_true(async || {
        described(&s.catalog, "a1", "double_eq")
            .await
            .is_some_and(|r| r.informal.is_some() && r.vector.is_some())
    })
    .await;
    assert_eq!(s.mocks.llm_calls.load(Ordering::SeqCst), 1);
    // `(n : ℕ)` is only a variable: there is nothing to judge.
    assert_eq!(s.mocks.judge_calls.load(Ordering::SeqCst), 0);

    // Another replica takes over and asks for nothing.
    s.tasks[first].abort();
    let (llm, embeds) = (
        s.mocks.llm_calls.load(Ordering::SeqCst),
        s.mocks.embed_calls.load(Ordering::SeqCst),
    );
    let again = s.engine().await;
    s.index(&again, true);
    until_true(async || again.leader.load(Ordering::Acquire)).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(s.mocks.llm_calls.load(Ordering::SeqCst), llm);
    assert_eq!(s.mocks.embed_calls.load(Ordering::SeqCst), embeds);
    let hits = search(&e, q).await;
    assert_eq!(hits[0].title.as_deref(), Some("Twice double_eq"));
    s.done((e, again)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_snapshot_description_is_judged_for_the_hypotheses_it_leaves_out() {
    let Some(mut s) = setup().await else { return };
    let half = snapshot_decl(
        "half_lt",
        "half_lt (n : ℕ) (h : 0 < n) : n / 2 < n",
        "Halving a positive number makes it smaller.",
    );
    create(&s.catalog, "a1", vec![half], &[]).await;
    let e = s.engine().await;
    s.index(&e, true);
    until_true(async || {
        described(&s.catalog, "a1", "half_lt")
            .await
            .is_some_and(|r| r.informal.is_some())
    })
    .await;
    assert_eq!(s.mocks.llm_calls.load(Ordering::SeqCst), 1);
    assert_eq!(s.mocks.judge_calls.load(Ordering::SeqCst), 1);
    s.done(e).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_model_declarations_are_embedded_from_docstrings() {
    let Some(mut s) = setup().await else { return };
    create(&s.catalog, "a1", doubling(), &[]).await;
    let e = s.engine().await;
    s.index(&e, false);
    until_true(async || {
        described(&s.catalog, "a1", "double_eq")
            .await
            .is_some_and(|r| r.vector.is_some() && r.informal.is_none())
    })
    .await;
    let hits = until(&e, about_doubling(SnapshotScope::All), |hits| {
        hits.first().is_some_and(|h| h.name == "double_eq")
    })
    .await;
    assert!(hits[0].title.is_none());
    assert_eq!(s.mocks.llm_calls.load(Ordering::SeqCst), 0);
    s.done(e).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn relabels_and_deletes_are_followed() {
    let Some(mut s) = setup().await else { return };
    let entry = create(&s.catalog, "a1", doubling(), &[("run", "1")]).await;
    let e = s.engine().await;
    s.index(&e, false);
    let run = |v: &str| about_doubling(labels(&[("run", v)]));
    until(&e, run("1"), |h| has(h, "double_eq")).await;

    let patch = BTreeMap::from([("run".to_string(), Some("2".to_string()))]);
    s.catalog.set_labels(&entry, &patch).await.unwrap();
    until(&e, run("2"), |h| has(h, "double_eq")).await;
    assert!(!has(&search(&e, run("1")).await, "double_eq"));

    s.catalog.remove_entry(&entry).await.unwrap();
    until(&e, about_doubling(SnapshotScope::All), |h| {
        !has(h, "double_eq")
    })
    .await;
    s.done(e).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn one_leader_describes_and_another_takes_over() {
    let Some(mut s) = setup().await else { return };
    create(&s.catalog, "a1", doubling(), &[]).await;
    let (one, two) = (s.engine().await, s.engine().await);
    let first = s.index(&one, true);
    until_true(async || one.leader.load(Ordering::Acquire)).await;
    s.index(&two, true);
    until_true(async || {
        described(&s.catalog, "a1", "double_eq")
            .await
            .is_some_and(|r| r.informal.is_some())
    })
    .await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(s.mocks.llm_calls.load(Ordering::SeqCst), 1);
    assert!(!two.leader.load(Ordering::Acquire));

    // The leader goes; the other takes over once its lease ends.
    s.tasks[first].abort();
    until_true(async || two.leader.load(Ordering::Acquire)).await;
    let other = vec![snapshot_decl(
        "halve_eq",
        "halve_eq (n : ℕ) : halve (2 * n) = n",
        "Halving undoes doubling.",
    )];
    create(&s.catalog, "b2", other, &[]).await;
    let q = Query {
        name: Some("halve_eq".into()),
        ..about_doubling(SnapshotScope::All)
    };
    let hits = until(&two, q, |h| has(h, "halve_eq")).await;
    assert_eq!(hits[0].module, "PisaSnap.sb2");
    s.done((one, two)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_module_with_many_entries() {
    let Some(mut s) = setup().await else { return };
    create(&s.catalog, "a1", doubling(), &[("run", "0")]).await;
    let mut entries = Vec::new();
    for i in 1..1000 {
        let run = i.to_string();
        let (e, _) = s
            .catalog
            .add_entry("a1", labelled(&[("run", &run)]))
            .await
            .unwrap()
            .unwrap();
        entries.push(e);
    }
    let e = s.engine().await;
    s.index(&e, false);
    let q = about_doubling(labels(&[("run", "500")]));
    let hits = until(&e, q, |h| has(h, "double_eq")).await;
    let hit = hits.iter().find(|h| h.name == "double_eq").unwrap();
    assert_eq!(
        hit.snapshot_ids,
        [format!("{}~{}", s.version, entries[499])]
    );
    let all = search(&e, about_doubling(SnapshotScope::All)).await;
    let hit = all.iter().find(|h| h.name == "double_eq").unwrap();
    assert_eq!(hit.snapshot_ids.len(), 10);
    s.done(e).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_name_in_two_modules_is_two_hits() {
    let Some(mut s) = setup().await else { return };
    create(&s.catalog, "a1", doubling(), &[("run", "1")]).await;
    create(&s.catalog, "b2", doubling(), &[("run", "2")]).await;
    let e = s.engine().await;
    s.index(&e, false);
    let q = Query {
        name: Some("double_eq".into()),
        ..about_doubling(SnapshotScope::All)
    };
    let hits = until(&e, q, |h| {
        h.iter().filter(|h| h.name == "double_eq").count() == 2
    })
    .await;
    let mut modules: Vec<&str> = hits
        .iter()
        .filter(|h| h.name == "double_eq")
        .map(|h| h.module.as_str())
        .collect();
    modules.sort();
    assert_eq!(modules, ["PisaSnap.sa1", "PisaSnap.sb2"]);
    s.done(e).await;
}

/// Search covers heads only: a snapshot leaves it once another replaces it,
/// and comes back when that one is deleted.
#[tokio::test(flavor = "multi_thread")]
async fn a_replaced_snapshot_leaves_search() {
    let Some(mut s) = setup().await else { return };
    let run = &[("run", "1")];
    let old = create(&s.catalog, "a1", doubling(), run).await;
    let e = s.engine().await;
    s.index(&e, false);
    until(&e, about_doubling(labels(run)), |h| {
        doubling_modules(h) == ["PisaSnap.sa1"]
    })
    .await;

    let new = replace(&s.catalog, "a2", doubling(), run, &old).await;
    for scope in [labels(run), SnapshotScope::All] {
        let hits = until(&e, about_doubling(scope), |h| {
            doubling_modules(h) == ["PisaSnap.sa2"]
        })
        .await;
        assert_eq!(
            ids_on(&hits, "PisaSnap.sa2"),
            [format!("{}~{new}", s.version)]
        );
    }

    s.catalog.remove_entry(&new).await.unwrap();
    for scope in [labels(run), SnapshotScope::All] {
        let hits = until(&e, about_doubling(scope), |h| {
            doubling_modules(h) == ["PisaSnap.sa1"]
        })
        .await;
        assert_eq!(
            ids_on(&hits, "PisaSnap.sa1"),
            [format!("{}~{old}", s.version)]
        );
    }
    s.done(e).await;
}

/// A module keeps its hits while one of its snapshots is a head, and they
/// list only its heads.
#[tokio::test(flavor = "multi_thread")]
async fn a_module_with_a_head_and_a_replaced_entry_stays() {
    let Some(mut s) = setup().await else { return };
    let run = &[("run", "1")];
    let e1 = create(&s.catalog, "a1", doubling(), run).await;
    let (e2, _) = s
        .catalog
        .add_entry("a1", labelled(run))
        .await
        .unwrap()
        .unwrap();
    let e3 = replace(&s.catalog, "a2", doubling(), run, &e1).await;
    let e = s.engine().await;
    s.index(&e, false);
    let id = |entry: &str| format!("{}~{entry}", s.version);
    for scope in [labels(run), SnapshotScope::All] {
        let hits = until(&e, about_doubling(scope), |h| {
            doubling_modules(h) == ["PisaSnap.sa1", "PisaSnap.sa2"]
        })
        .await;
        assert_eq!(ids_on(&hits, "PisaSnap.sa1"), [id(&e2)]);
        assert_eq!(ids_on(&hits, "PisaSnap.sa2"), [id(&e3)]);
    }
    s.done(e).await;
}

/// Deleting the snapshot between two re-points the last at the first, which
/// stays replaced; deleting the last with its branch makes the first a head.
#[tokio::test(flavor = "multi_thread")]
async fn a_splice_and_a_branch_delete_move_heads() {
    let Some(mut s) = setup().await else { return };
    let run = &[("run", "1")];
    let e = s.engine().await;
    s.index(&e, false);
    let first = create(&s.catalog, "a1", doubling(), run).await;
    let between = replace(&s.catalog, "a2", doubling(), run, &first).await;
    let last = replace(&s.catalog, "a3", doubling(), run, &between).await;
    for scope in [labels(run), SnapshotScope::All] {
        until(&e, about_doubling(scope), |h| {
            doubling_modules(h) == ["PisaSnap.sa3"]
        })
        .await;
    }

    s.catalog.remove_entry(&between).await.unwrap();
    caught_up(&s.catalog, &e, "b1").await;
    for scope in [labels(run), SnapshotScope::All] {
        let hits = search(&e, about_doubling(scope)).await;
        assert_eq!(doubling_modules(&hits), ["PisaSnap.sa3"]);
    }

    s.catalog.remove_branch(&last).await.unwrap();
    for scope in [labels(run), SnapshotScope::All] {
        until(&e, about_doubling(scope), |h| {
            doubling_modules(h) == ["PisaSnap.sa1"]
        })
        .await;
    }
    s.done(e).await;
}

/// A new leader's reconcile sets which snapshots are heads, with no change
/// log to follow.
#[tokio::test(flavor = "multi_thread")]
async fn reconcile_sets_heads() {
    let Some(mut s) = setup().await else { return };
    let run = &[("run", "1")];
    let old = create(&s.catalog, "a1", doubling(), run).await;
    replace(&s.catalog, "a2", doubling(), run, &old).await;
    s.catalog.prune_log(Duration::ZERO).await.unwrap();
    let e = s.engine().await;
    s.index(&e, false);
    for scope in [labels(run), SnapshotScope::All] {
        let hits = until(&e, about_doubling(scope), |h| has(h, "double_eq")).await;
        assert_eq!(doubling_modules(&hits), ["PisaSnap.sa2"]);
    }
    s.done(e).await;
}

/// An engine over `s`'s collection that keeps references in `db`: a
/// database of the test's own, as a pass embeds and indexes every library's
/// references, another test's too.
async fn keeping(s: &Setup, db: &Db) -> Arc<Engine> {
    let mut e = s.open().await;
    e.references = Some(References::new(db.clone()));
    Arc::new(e)
}

/// A library of references of the test's own.
fn registry(s: &Setup) -> String {
    format!("registry-{}", s.env_id)
}

fn reference(id: &str, rev: &str, title: &str) -> Reference {
    Reference {
        id: id.into(),
        rev: rev.into(),
        title: title.into(),
        ..Default::default()
    }
}

/// Serves `engine`'s API as a server does, each request within the scope
/// its `Pisa-Scope` header gives; returns its URL.
async fn serve(s: &mut Setup, engine: &Arc<Engine>) -> String {
    use pisa_db::scope::{Scope, within};
    let search = pisa_search::server::Search::ready(engine.clone(), Versions::default(), None);
    let scoped = async |req: axum::extract::Request, next: axum::middleware::Next| {
        let header = req.headers().get(pisa_protocol::scope::HEADER);
        let scope = header.map(|h| Scope::parse(h.to_str().unwrap()).unwrap());
        within(scope.unwrap_or_default(), next.run(req)).await
    };
    let app = pisa_search::server::router(search).layer(axum::middleware::from_fn(scoped));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    (s.tasks).push(tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap()
    }));
    url
}

/// The id and revision of each of `library`'s references that `env_id`'s
/// collection has a point for, in order.
async fn indexed(q: &Qdrant, env_id: &str, library: &str) -> Vec<(String, String)> {
    let filter = json!({"must": [
        {"key": "source", "match": {"value": "reference"}},
        {"key": "library", "match": {"value": library}},
    ]});
    let (found, _) = q
        .scroll(
            &points::collection(env_id),
            filter,
            json!(["name", "rev", "kind"]),
            100,
            None,
        )
        .await
        .unwrap();
    let mut have: Vec<(String, String)> = found
        .into_iter()
        .map(|p| {
            let p = p.payload.unwrap();
            assert_eq!(p["kind"], "reference");
            let text = |field: &str| p[field].as_str().unwrap().to_string();
            (text("name"), text("rev"))
        })
        .collect();
    have.sort();
    have
}

fn revs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(id, rev)| (id.to_string(), rev.to_string()))
        .collect()
}

/// A pushed reference is kept and indexed; pushed again, it is replaced;
/// deleted, it is gone.
#[tokio::test(flavor = "multi_thread")]
async fn references_are_kept_and_indexed() {
    let Some(mut s) = setup().await else { return };
    let db = Db::memory().await;
    let e = keeping(&s, &db).await;
    let url = serve(&mut s, &e).await;
    let library = registry(&s);
    let c = reqwest::Client::new();
    let at = |path: &str| format!("{url}/references/{library}{path}");
    let put = async |references: Value| {
        let body = json!({"references": references});
        c.put(at("")).json(&body).send().await.unwrap().status()
    };
    let listed = async || -> Value { c.get(at("")).send().await.unwrap().json().await.unwrap() };
    assert_eq!(listed().await, json!({"references": []}));

    let pushed = json!([
        {"id": "b", "rev": "1", "title": "Halving a number",
         "summary": "Half of twice a number is the number."},
        {"id": "a", "rev": "1", "title": "Doubling a number",
         "names": ["Registry.double_eq"], "url": "https://registry.test/a"},
    ]);
    assert_eq!(put(pushed).await, 204);
    assert_eq!(
        listed().await,
        json!({"references": [{"id": "a", "rev": "1"}, {"id": "b", "rev": "1"}]})
    );
    let have = indexed(&s.q, &s.env_id, &library).await;
    assert_eq!(have, revs(&[("a", "1"), ("b", "1")]));
    // Embedded in one request, as documents: no instruction.
    assert_eq!(s.mocks.embed_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        s.mocks.embedded.lock().unwrap()[0],
        [
            "Halving a number\nHalf of twice a number is the number.",
            "Doubling a number\nRegistry.double_eq"
        ]
    );

    assert_eq!(
        put(json!([{"id": "a", "rev": "2", "title": "Doubling"}])).await,
        204
    );
    let have = indexed(&s.q, &s.env_id, &library).await;
    assert_eq!(have, revs(&[("a", "2"), ("b", "1")]));
    assert_eq!(
        listed().await["references"][0],
        json!({"id": "a", "rev": "2"})
    );

    for id in ["b", "b", "a"] {
        // One that isn't there is gone already.
        let deleted = c.delete(at(&format!("/{id}"))).send().await.unwrap();
        assert_eq!(deleted.status(), 204);
    }
    assert_eq!(listed().await, json!({"references": []}));
    assert!(indexed(&s.q, &s.env_id, &library).await.is_empty());
    s.done(e).await;
}

/// A push names a library of its own, and gives each reference an id, a
/// revision and a title.
#[tokio::test(flavor = "multi_thread")]
async fn a_push_is_checked() {
    let Some(mut s) = setup().await else { return };
    let db = Db::memory().await;
    let e = keeping(&s, &db).await;
    let url = serve(&mut s, &e).await;
    let library = registry(&s);
    let c = reqwest::Client::new();
    let put = async |library: &str, references: Value| -> (u16, Value) {
        let body = json!({"references": references});
        let r = c.put(format!("{url}/references/{library}")).json(&body);
        let r = r.send().await.unwrap();
        (r.status().as_u16(), r.json().await.unwrap())
    };
    let one = json!([{"id": "a", "rev": "1", "title": "T"}]);
    // What pisa compiled is its declarations', however it is spelled.
    for compiled in ["Mathlib", "mathlib", "PisaSnap"] {
        let (status, body) = put(compiled, one.clone()).await;
        assert_eq!(status, 400, "{compiled}: {body}");
        let message = body["error"]["message"].as_str().unwrap();
        assert!(message.contains("a library of declarations"), "{message}");
    }
    for missing in ["id", "rev", "title"] {
        let mut references = one.clone();
        references[0][missing] = json!(" ");
        let (status, body) = put(&library, references).await;
        assert_eq!(
            (status, &body["error"]["kind"]),
            (400, &json!("bad_request"))
        );
    }
    // An id is a path segment where it is deleted, and no URL keeps these.
    for id in [".", ".."] {
        let mut references = one.clone();
        references[0]["id"] = json!(id);
        let (status, body) = put(&library, references).await;
        assert_eq!(status, 400, "{id}: {body}");
    }
    let many: Vec<Value> = (0..65)
        .map(|i| json!({"id": i.to_string(), "rev": "1", "title": "T"}))
        .collect();
    assert_eq!(put(&library, json!(many)).await.0, 400);
    assert!(references::list(&e, &library).await.unwrap().is_empty());
    assert_eq!(s.mocks.embed_calls.load(Ordering::SeqCst), 0);
    s.done(e).await;
}

/// Within a scope, references are read and never changed.
#[tokio::test(flavor = "multi_thread")]
async fn a_scope_changes_no_reference() {
    let Some(mut s) = setup().await else { return };
    let db = Db::memory().await;
    let e = keeping(&s, &db).await;
    let url = serve(&mut s, &e).await;
    let library = registry(&s);
    references::put(&e, &library, vec![reference("a", "1", "Doubling")])
        .await
        .unwrap();
    let c = reqwest::Client::new();
    let at = |path: &str| format!("{url}/references/{library}{path}");
    let scope = ("Pisa-Scope", "user=1");
    let body = json!({"references": [{"id": "b", "rev": "1", "title": "Halving"}]});
    let put = c.put(at("")).header(scope.0, scope.1).json(&body);
    let delete = c.delete(at("/a")).header(scope.0, scope.1);
    for refused in [put, delete] {
        let r = refused.send().await.unwrap();
        assert_eq!(r.status(), 403);
        let body: Value = r.json().await.unwrap();
        assert_eq!(body["error"]["kind"], "forbidden", "{body}");
    }
    let listed = c.get(at("")).header(scope.0, scope.1).send().await.unwrap();
    let listed: Value = listed.json().await.unwrap();
    assert_eq!(listed, json!({"references": [{"id": "a", "rev": "1"}]}));
    let have = indexed(&s.q, &s.env_id, &library).await;
    assert_eq!(have, revs(&[("a", "1")]));
    references::delete(&e, &library, "a").await.unwrap();
    s.done(e).await;
}

/// A push whose points can't be written has kept its references, and wakes
/// the pass, which indexes them.
#[tokio::test(flavor = "multi_thread")]
async fn a_push_that_fails_is_indexed_by_the_pass_it_wakes() {
    let Some(mut s) = setup().await else { return };
    let db = Db::memory().await;
    let store = References::new(db.clone());
    let library = registry(&s);
    // A Qdrant that refuses the coming writes of points, and is `s`'s
    // otherwise.
    let (refusals, answered) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let qdrant = {
        let (refusals, answered) = (refusals.clone(), answered.clone());
        let real = std::env::var("PISA_TEST_QDRANT_URL").unwrap();
        let http = reqwest::Client::new();
        move |req: axum::extract::Request| {
            let (refusals, answered) = (refusals.clone(), answered.clone());
            let (real, http) = (real.clone(), http.clone());
            async move {
                let write = req.method() == "PUT" && req.uri().path().ends_with("/points");
                let less = |n: usize| n.checked_sub(1);
                if write && (refusals.try_update(Ordering::SeqCst, Ordering::SeqCst, less)).is_ok()
                {
                    return (StatusCode::INTERNAL_SERVER_ERROR, Vec::new());
                }
                let to = http.request(req.method().clone(), format!("{real}{}", req.uri()));
                let body = axum::body::to_bytes(req.into_body(), usize::MAX);
                let to = to.header("content-type", "application/json");
                let r = to.body(body.await.unwrap()).send().await.unwrap();
                let answer = (r.status(), r.bytes().await.unwrap().to_vec());
                answered.fetch_add(1, Ordering::SeqCst);
                answer
            }
        }
    };
    let app = axum::Router::new().fallback(qdrant);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    (s.tasks).push(tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap()
    }));
    let mut e = s.open().await;
    e.references = Some(store.clone());
    e.q = Qdrant::new(&url, None).unwrap();
    let e = Arc::new(e);
    // The first pass finds nothing to write; the next is hours away.
    (s.tasks).push(tokio::spawn(references::keep_in_step(e.clone())));
    until_true(async || answered.load(Ordering::SeqCst) == 1).await;

    refusals.store(1, Ordering::SeqCst);
    let both = vec![
        reference("a", "1", "Doubling"),
        reference("b", "1", "Halving"),
    ];
    assert!(references::put(&e, &library, both).await.is_err());
    let kept = revs(&[("a", "1"), ("b", "1")]);
    assert_eq!(store.revs(&library).await.unwrap(), kept);
    until_true(async || indexed(&s.q, &s.env_id, &library).await == kept).await;
    s.done(e).await;
}

/// Another collection, as a new version's is, gets the references the
/// database keeps without embedding them again, then what changed since,
/// and loses what is gone.
#[tokio::test(flavor = "multi_thread")]
async fn a_collection_is_brought_in_step_with_what_is_kept() {
    let (Some(s), Some(other)) = (setup().await, setup().await) else {
        return;
    };
    let db = Db::memory().await;
    let e = keeping(&s, &db).await;
    let library = registry(&s);
    let both = vec![
        reference("a", "1", "Doubling"),
        reference("b", "1", "Halving"),
    ];
    references::put(&e, &library, both).await.unwrap();
    let embeds = s.mocks.embed_calls.load(Ordering::SeqCst);

    let new = keeping(&other, &db).await;
    assert!(indexed(&other.q, &other.env_id, &library).await.is_empty());
    references::reconcile(&new).await.unwrap();
    let have = indexed(&other.q, &other.env_id, &library).await;
    assert_eq!(have, revs(&[("a", "1"), ("b", "1")]));

    references::put(&e, &library, vec![reference("a", "2", "Doubling twice")])
        .await
        .unwrap();
    references::delete(&e, &library, "b").await.unwrap();
    let embeds = embeds + 1;
    references::reconcile(&new).await.unwrap();
    let have = indexed(&other.q, &other.env_id, &library).await;
    assert_eq!(have, revs(&[("a", "2")]));
    assert_eq!(other.mocks.embed_calls.load(Ordering::SeqCst), 0);
    assert_eq!(s.mocks.embed_calls.load(Ordering::SeqCst), embeds);

    references::delete(&e, &library, "a").await.unwrap();
    s.done(e).await;
    other.done(new).await;
}

/// A vector of another model isn't the collection's: the reference is
/// embedded again, and kept with the new one.
#[tokio::test(flavor = "multi_thread")]
async fn a_reference_of_another_model_is_embedded_again() {
    let Some(s) = setup().await else { return };
    let db = Db::memory().await;
    let e = keeping(&s, &db).await;
    let library = registry(&s);
    let store = References::new(db.clone());
    let record = |model: &str| references::Record {
        reference: reference("a", "1", "Doubling"),
        model: Some(model.into()),
        vector: Some("00".repeat(dense::DIMS)),
    };
    let kept = Kept {
        id: "a".into(),
        rev: "1".into(),
        record: json!(record("another")),
    };
    store.put(&library, &[kept]).await.unwrap();

    references::reconcile(&e).await.unwrap();
    let have = indexed(&s.q, &s.env_id, &library).await;
    assert_eq!(have, revs(&[("a", "1")]));
    assert_eq!(s.mocks.embedded.lock().unwrap()[0], ["Doubling"]);
    let kept = store.get(&library, &["a".to_string()]).await.unwrap();
    let kept: references::Record = serde_json::from_value(kept[0].record.clone()).unwrap();
    assert_eq!(kept.model.as_deref(), Some(MODEL));
    assert_ne!(kept.vector, record(MODEL).vector);
    // In step now: nothing is embedded or written.
    references::reconcile(&e).await.unwrap();
    assert_eq!(s.mocks.embed_calls.load(Ordering::SeqCst), 1);

    references::delete(&e, &library, "a").await.unwrap();
    s.done(e).await;
}

/// A vector that can't be read, as one of other dimensions is, is made
/// again, though it is of the collection's model.
#[tokio::test(flavor = "multi_thread")]
async fn a_vector_that_cant_be_read_is_made_again() {
    let Some(s) = setup().await else { return };
    let db = Db::memory().await;
    let e = keeping(&s, &db).await;
    let library = registry(&s);
    let store = References::new(db.clone());
    let kept = Kept {
        id: "a".into(),
        rev: "1".into(),
        record: json!(references::Record {
            reference: reference("a", "1", "Doubling"),
            model: Some(MODEL.into()),
            vector: Some("00".repeat(dense::DIMS + 1)),
        }),
    };
    store.put(&library, &[kept]).await.unwrap();

    references::reconcile(&e).await.unwrap();
    assert_eq!(s.mocks.embedded.lock().unwrap()[0], ["Doubling"]);
    let kept = store.get(&library, &["a".to_string()]).await.unwrap();
    let kept: references::Record = serde_json::from_value(kept[0].record.clone()).unwrap();
    assert_eq!(kept.vector.unwrap().len(), 2 * dense::DIMS);
    // In step now: nothing is embedded.
    references::reconcile(&e).await.unwrap();
    assert_eq!(s.mocks.embed_calls.load(Ordering::SeqCst), 1);

    references::delete(&e, &library, "a").await.unwrap();
    s.done(e).await;
}

/// A reference pushed to a server that embeds nothing has no vector. A
/// server that embeds makes it, though the point is at the reference's
/// revision.
#[tokio::test(flavor = "multi_thread")]
async fn a_reference_without_a_vector_is_embedded_by_a_server_that_can() {
    let Some(s) = setup().await else { return };
    let db = Db::memory().await;
    let store = References::new(db.clone());
    let library = registry(&s);
    let mut without = s.open().await;
    without.embedder = None;
    without.references = Some(store.clone());
    references::put(&without, &library, vec![reference("a", "1", "Doubling")])
        .await
        .unwrap();
    let with_vector = async || -> usize {
        let filter = json!({"must": [
            {"key": "library", "match": {"value": library}},
            {"has_vector": "dense"},
        ]});
        let collection = points::collection(&s.env_id);
        let found = s.q.scroll(&collection, filter, json!(false), 10, None);
        found.await.unwrap().0.len()
    };
    // In step, for a server that can't embed.
    references::reconcile(&without).await.unwrap();
    assert_eq!(with_vector().await, 0);
    assert_eq!(s.mocks.embed_calls.load(Ordering::SeqCst), 0);

    let e = keeping(&s, &db).await;
    references::reconcile(&e).await.unwrap();
    assert_eq!(s.mocks.embedded.lock().unwrap()[0], ["Doubling"]);
    assert_eq!(with_vector().await, 1);
    let kept = store.get(&library, &["a".to_string()]).await.unwrap();
    let kept: references::Record = serde_json::from_value(kept[0].record.clone()).unwrap();
    assert_eq!(kept.model.as_deref(), Some(MODEL));
    assert!(kept.vector.is_some());
    // In step now, for both: nothing is embedded, and the vector stays.
    references::reconcile(&e).await.unwrap();
    references::reconcile(&without).await.unwrap();
    assert_eq!(s.mocks.embed_calls.load(Ordering::SeqCst), 1);
    assert_eq!(with_vector().await, 1);

    references::delete(&e, &library, "a").await.unwrap();
    s.done(e).await;
}

/// What is gone leaves the collection, though the pass can't embed what it
/// has to.
#[tokio::test(flavor = "multi_thread")]
async fn a_pass_that_cant_embed_still_deletes_what_is_gone() {
    let Some(s) = setup().await else { return };
    let db = Db::memory().await;
    let e = keeping(&s, &db).await;
    let library = registry(&s);
    let store = References::new(db.clone());
    let gone = vec![reference("a", "1", "Doubling")];
    references::put(&e, &library, gone).await.unwrap();
    store.delete(&library, "a").await.unwrap();
    let other = Kept {
        id: "b".into(),
        rev: "1".into(),
        record: json!(references::Record {
            reference: reference("b", "1", "Halving"),
            model: Some("another".into()),
            vector: Some("00".repeat(dense::DIMS)),
        }),
    };
    store.put(&library, &[other]).await.unwrap();

    s.mocks.embed_failures.store(1, Ordering::SeqCst);
    assert!(references::reconcile(&e).await.is_err());
    assert!(indexed(&s.q, &s.env_id, &library).await.is_empty());
    s.done(e).await;
}

/// Embedding takes a while, and a reference can be pushed again or deleted
/// meanwhile: the pass keeps a vector for what it read only, and indexes
/// nothing else.
#[tokio::test(flavor = "multi_thread")]
async fn a_reference_changed_while_it_is_embedded_stays_as_changed() {
    let Some(s) = setup().await else { return };
    let db = Db::memory().await;
    let store = References::new(db.clone());
    let library = registry(&s);
    let kept = |id: &str, rev: &str, model: &str| Kept {
        id: id.into(),
        rev: rev.into(),
        record: json!(references::Record {
            reference: reference(id, rev, "Doubling"),
            model: Some(model.into()),
            vector: Some("00".repeat(dense::DIMS)),
        }),
    };
    let old = [kept("a", "1", "another"), kept("b", "1", "another")];
    store.put(&library, &old).await.unwrap();
    let e = keeping(&s, &db).await;
    s.mocks.embed_delay_ms.store(1000, Ordering::SeqCst);
    let pass = tokio::spawn({
        let e = e.clone();
        async move { references::reconcile(&e).await }
    });
    until_true(async || s.mocks.embed_calls.load(Ordering::SeqCst) == 1).await;
    store.put(&library, &[kept("a", "2", MODEL)]).await.unwrap();
    store.delete(&library, "b").await.unwrap();
    pass.await.unwrap().unwrap();

    assert_eq!(store.revs(&library).await.unwrap(), revs(&[("a", "2")]));
    assert!(indexed(&s.q, &s.env_id, &library).await.is_empty());
    // The next pass indexes what is kept, with the vector it has.
    references::reconcile(&e).await.unwrap();
    let have = indexed(&s.q, &s.env_id, &library).await;
    assert_eq!(have, revs(&[("a", "2")]));
    assert_eq!(s.mocks.embed_calls.load(Ordering::SeqCst), 1);

    references::delete(&e, &library, "a").await.unwrap();
    s.done(e).await;
}

/// A query that doesn't ask for references finds none: what it found before
/// one was pushed.
#[tokio::test(flavor = "multi_thread")]
async fn a_query_finds_no_reference_it_didnt_ask_for() {
    let Some(s) = setup().await else { return };
    let db = Db::memory().await;
    let e = keeping(&s, &db).await;
    let library = registry(&s);
    let queries = [
        Query {
            description: Some("addition of natural numbers is commutative".into()),
            limit: 50,
            ..Default::default()
        },
        Query {
            name: Some("Nat.add_comm".into()),
            limit: 50,
            ..Default::default()
        },
    ];
    let mut before = Vec::new();
    for q in &queries {
        before.push(names(&search(&e, q.clone()).await).join(" "));
    }
    let about = Reference {
        summary: "Addition of natural numbers is commutative.".into(),
        names: vec!["Nat.add_comm".into()],
        ..reference("Nat.add_comm", "1", "Commutativity of addition")
    };
    references::put(&e, &library, vec![about]).await.unwrap();
    for (q, before) in queries.iter().zip(before) {
        let hits = search(&e, q.clone()).await;
        assert_eq!(names(&hits).join(" "), before);
        assert!(hits.iter().all(|h| h.kind != "reference"), "{hits:?}");
    }
    references::delete(&e, &library, "Nat.add_comm")
        .await
        .unwrap();
    s.done(e).await;
}

/// A query that asks for references finds them among the declarations, in
/// one list, whatever libraries and kinds it restricts declarations to.
#[tokio::test(flavor = "multi_thread")]
async fn a_query_that_asks_finds_references_among_declarations() {
    let Some(s) = setup().await else { return };
    let db = Db::memory().await;
    let e = keeping(&s, &db).await;
    let library = registry(&s);
    let commutes = Reference {
        summary: "Adding two natural numbers in either order gives the same sum.".into(),
        names: vec!["Registry.add_commutes".into()],
        url: Some("https://registry.test/c1".into()),
        ..reference("c1", "1", "Addition of natural numbers is commutative")
    };
    let unrelated = Reference {
        summary: "Every bounded monotone sequence converges.".into(),
        ..reference("m1", "1", "Monotone convergence")
    };
    references::put(&e, &library, vec![commutes, unrelated])
        .await
        .unwrap();
    let asking = |q: Query| Query {
        references: true,
        ..q
    };
    let about = asking(Query {
        description: Some("addition of natural numbers is commutative".into()),
        ..Default::default()
    });
    let r = result(&e, &about).await;
    assert!(complete(&r), "{r:?}");
    let hits = r.hits;
    // The declaration and the reference that say it, before what doesn't.
    let mut first = names(&hits[..2]);
    first.sort();
    assert_eq!(first, ["Nat.add_comm", "c1"], "{:?}", names(&hits));
    assert!(hits.is_sorted_by(|a, b| a.score >= b.score));
    let hit = hits.iter().find(|h| h.name == "c1").unwrap();
    assert_eq!(
        (hit.kind.as_str(), &hit.library, hit.module.as_str()),
        ("reference", &library, "")
    );
    assert_eq!(hit.signature, "");
    assert_eq!(
        hit.title.as_deref(),
        Some("Addition of natural numbers is commutative")
    );
    assert_eq!(
        hit.summary.as_deref(),
        Some("Adding two natural numbers in either order gives the same sum.")
    );
    assert_eq!(hit.description_source.as_ref(), Some(&library));
    assert_eq!(hit.source_url.as_deref(), Some("https://registry.test/c1"));
    assert!(hit.snapshot_ids.is_empty() && hit.status.is_none() && hit.verified.is_none());
    assert!(
        hit.text
            .contains("Addition of natural numbers is commutative")
            && hit.text.contains("a reference, not a declaration"),
        "{}",
        hit.text
    );

    // Libraries and kinds are the declarations'.
    let restricted = Query {
        libraries: vec!["Mathlib".into()],
        kinds: vec!["theorem".into()],
        ..about.clone()
    };
    let hits = search(&e, restricted).await;
    assert!(has(&hits, "c1") && has(&hits, "Nat.add_comm"), "{hits:?}");

    // The kind `reference` is no declaration's: references alone.
    let mut alone = Query {
        kinds: vec!["Reference".into()],
        ..about.clone()
    };
    e.check_filters(&mut alone).unwrap();
    assert_eq!(alone.kinds, ["reference"]);
    assert_eq!(names(&search(&e, alone.clone()).await), ["c1", "m1"]);
    alone.references = false;
    let refused = e.check_filters(&mut alone).unwrap_err();
    assert!(refused.contains("references: true"), "{refused}");

    // By the names it is about, and by its id.
    let named = asking(Query {
        name: Some("Registry.add_comutes".into()),
        ..Default::default()
    });
    assert_eq!(search(&e, named).await[0].name, "c1");
    let id = asking(Query {
        name: Some("m1".into()),
        ..Default::default()
    });
    assert_eq!(search(&e, id).await[0].name, "m1");

    let text = Query {
        format: pisa_protocol::search::Format::Text,
        ..about
    };
    let text = result(&e, &text).await.text.unwrap();
    assert!(text.contains("reference · registry-"), "{text}");
    for id in ["c1", "m1"] {
        references::delete(&e, &library, id).await.unwrap();
    }
    s.done(e).await;
}

/// A reference whose id is a declaration's name is a hit of its own.
#[tokio::test(flavor = "multi_thread")]
async fn a_reference_is_not_folded_into_a_declaration_of_its_name() {
    let Some(s) = setup().await else { return };
    let db = Db::memory().await;
    let e = keeping(&s, &db).await;
    let library = registry(&s);
    let same = reference("Nat.add_comm", "1", "Commutativity of addition");
    references::put(&e, &library, vec![same]).await.unwrap();
    let q = Query {
        name: Some("Nat.add_comm".into()),
        references: true,
        ..Default::default()
    };
    let hits = search(&e, q).await;
    let mut kinds: Vec<&str> = (hits.iter().filter(|h| h.name == "Nat.add_comm"))
        .map(|h| h.kind.as_str())
        .collect();
    kinds.sort();
    assert_eq!(kinds, ["reference", "theorem"], "{hits:?}");
    references::delete(&e, &library, "Nat.add_comm")
        .await
        .unwrap();
    s.done(e).await;
}
