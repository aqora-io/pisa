//! Tenancy by labels: a request's scope, the `Pisa-Scope` header, labels
//! what it creates, and bounds what it names or reaches, which is a 404
//! outside the scope. A request without one is bounded by nothing.

mod common;

use common::Cluster;
use reqwest::Method;
use serde_json::{Value, json};

const A: &str = "user=a";
const B: &str = "user=b";
const A_PUBLIC: &str = "user=a; readonly public=true";
const B_PUBLIC: &str = "user=b; readonly public=true";
const PUBLIC: &str = "readonly public=true";
const SPEC: &str = "import Foo\n\ntheorem t : 1 = 1 := sorry";
const PROOF: &str = "import Foo\n\ntheorem t : 1 = 1 := rfl";
const SHARED: &str = "import Foo\n\ntheorem shared1 : 1 = 1 := rfl";

/// `method` on `path` in `scope` (none for ""), with `body` if given.
async fn send(
    c: &Cluster,
    scope: &str,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> (u16, Value) {
    let mut req = c.client.request(method, c.url(path));
    if !scope.is_empty() {
        req = req.header("pisa-scope", scope);
    }
    if let Some(body) = body {
        req = req.json(&body);
    }
    let r = req.send().await.unwrap();
    let status = r.status().as_u16();
    let text = r.text().await.unwrap();
    let body = if text.is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&text).unwrap_or(Value::String(text))
    };
    (status, body)
}

async fn post(c: &Cluster, scope: &str, path: &str, body: Value) -> (u16, Value) {
    send(c, scope, Method::POST, path, Some(body)).await
}

async fn get(c: &Cluster, scope: &str, path: &str) -> (u16, Value) {
    send(c, scope, Method::GET, path, None).await
}

async fn create(c: &Cluster, scope: &str, body: Value) -> Value {
    let (status, r) = post(c, scope, "/snapshots", body).await;
    assert_eq!(status, 200, "{r}");
    assert!(r["snapshot"].is_object(), "{r}");
    r
}

fn id(r: &Value) -> &str {
    r["snapshot"]["id"].as_str().unwrap()
}

fn listed(r: &Value) -> Vec<&str> {
    let snapshots = r["snapshots"].as_array().unwrap();
    snapshots
        .iter()
        .map(|s| s["id"].as_str().unwrap())
        .collect()
}

/// B's snapshots: `shared`, labelled `public=true`, with the key `k` and
/// in the run `shared`, and `private`, which isn't public.
async fn published(c: &Cluster) -> (Value, Value) {
    let shared =
        json!({"code": SHARED, "labels": {"public": "true"}, "key": "k", "name": "shared"});
    let private = json!({"code": "import Foo\n\ntheorem private1 : 1 = 1 := rfl"});
    (create(c, B, shared).await, create(c, B, private).await)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_scope_labels_what_it_creates_and_bounds_what_it_reads() {
    let c = Cluster::start(&[("w0", "v", 1)]).await;
    let mine = create(&c, A, json!({"code": SPEC, "labels": {"run": "1"}})).await;
    assert_eq!(mine["snapshot"]["labels"], json!({"run": "1", "user": "a"}));
    let path = format!("/snapshots/{}", id(&mine));

    assert_eq!(listed(&get(&c, A, "/snapshots").await.1), [id(&mine)]);
    assert!(listed(&get(&c, B, "/snapshots").await.1).is_empty());
    assert_eq!(
        get(&c, "", "/snapshots").await.1["snapshots"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    // Everything that names it from elsewhere finds nothing.
    assert_eq!(get(&c, B, &path).await.0, 404);
    let relabel = json!({"labels": {"run": "2"}});
    assert_eq!(
        send(&c, B, Method::PATCH, &path, Some(relabel.clone()))
            .await
            .0,
        404
    );
    assert_eq!(
        post(&c, B, &format!("{path}/verify"), json!({})).await.0,
        404
    );
    assert_eq!(get(&c, B, &format!("{path}/dependents")).await.0, 404);
    let replacing = json!({"code": PROOF, "replaces": {"snapshot_id": id(&mine)}});
    let (_, r) = post(&c, B, "/snapshots", replacing.clone()).await;
    assert_eq!(r["check"]["error"]["kind"], "not_found", "{r}");
    assert_eq!(send(&c, B, Method::DELETE, &path, None).await.0, 404);
    // Its scope's label can't change; the rest can.
    let (status, r) = send(
        &c,
        A,
        Method::PATCH,
        &path,
        Some(json!({"labels": {"user": null}})),
    )
    .await;
    assert_eq!(status, 400, "{r}");
    assert_eq!(
        send(&c, A, Method::PATCH, &path, Some(relabel)).await.0,
        200
    );
    // A create can't label itself out of its scope.
    let (status, r) = post(
        &c,
        A,
        "/snapshots",
        json!({"code": PROOF, "labels": {"user": "b"}}),
    )
    .await;
    assert!(
        status == 400 || r["check"]["error"]["kind"] == "bad_request",
        "{r}"
    );
    // A replacement in the scope is stamped too.
    let proof = create(&c, A, replacing).await;
    assert_eq!(proof["snapshot"]["labels"]["user"], "a");
    // A header that isn't a scope is a 400.
    assert_eq!(get(&c, "user", "/snapshots").await.0, 400);
}

#[tokio::test(flavor = "multi_thread")]
async fn keys_names_and_imports_keep_to_their_scope() {
    let c = Cluster::start(&[("w0", "v", 1)]).await;
    let lemma = "import Foo\n\ntheorem lemma1 : 1 = 1 := rfl";
    let a = create(&c, A, json!({"code": lemma, "key": "k", "name": "lemma"})).await;
    // The same key and name are another tenant's to take.
    let b = create(
        &c,
        B,
        json!({"code": format!("{lemma}\n-- b"), "key": "k", "name": "lemma"}),
    )
    .await;
    assert_ne!(id(&a), id(&b));
    let again = create(&c, A, json!({"code": lemma, "key": "k"})).await;
    assert_eq!(id(&again), id(&a));

    // A name resolves in the scope it is asked in.
    let uses = "import PisaRun.lemma\n\nneeds lemma1\ntheorem u : 1 = 1 := lemma1";
    let (_, r) = post(&c, A, "/check", json!({"code": uses})).await;
    assert_eq!(r["runs"][0]["snapshot_id"], id(&a), "{r}");
    let (_, r) = post(&c, B, "/check", json!({"code": uses})).await;
    assert_eq!(r["runs"][0]["snapshot_id"], id(&b), "{r}");
    let (_, r) = post(&c, "user=c", "/check", json!({"code": uses})).await;
    assert_eq!(r["error"]["kind"], "not_found", "{r}");
    // So does a run read by its name, and one is named in its scope only.
    assert_eq!(get(&c, A, "/runs/lemma").await.1["snapshot_id"], id(&a));
    assert_eq!(get(&c, B, "/runs/lemma").await.1["snapshot_id"], id(&b));
    assert_eq!(get(&c, "user=c", "/runs/lemma").await.0, 404);
    let named = json!({"snapshot_id": id(&a)});
    let (status, _) = send(&c, B, Method::PUT, "/runs/mine", Some(named.clone())).await;
    assert_eq!(status, 404);
    assert_eq!(
        send(&c, A, Method::PUT, "/runs/mine", Some(named)).await.0,
        200
    );
    assert_eq!(get(&c, A, "/runs/lemma").await.0, 404);
    assert_eq!(get(&c, B, "/runs/lemma").await.0, 200);
    assert_eq!(get(&c, B, "/runs/mine").await.0, 404);

    // A module by its hash, only from a scope with a snapshot of it.
    let by_hash = format!(
        "{}\n\nneeds lemma1",
        a["snapshot"]["header"].as_str().unwrap()
    );
    let (_, r) = post(&c, A, "/check", json!({"code": by_hash})).await;
    assert_eq!(r["ok"], true, "{r}");
    let (_, r) = post(&c, B, "/check", json!({"code": by_hash})).await;
    assert_eq!(r["error"]["kind"], "not_found", "{r}");
    let (_, r) = post(&c, B, "/snapshots", json!({"code": by_hash})).await;
    assert_eq!(r["check"]["error"]["kind"], "not_found", "{r}");
    let (_, r) = post(&c, "", "/check", json!({"code": by_hash})).await;
    assert_eq!(r["ok"], true, "without a scope: {r}");
    // An open document's module, never.
    let doc = "import PisaDocs.D0123\n\ntheorem v : True := trivial";
    let (_, r) = post(&c, "", "/check", json!({"code": doc})).await;
    assert_eq!(r["error"]["kind"], "bad_request", "{r}");
}

#[tokio::test(flavor = "multi_thread")]
async fn documents_sessions_states_and_jobs_keep_to_their_scope() {
    let c = Cluster::start_beam(&[("w0", "v", 1)]).await;
    let code = "theorem t : 1 = 1 := by\n  sorry";
    let (status, doc) = post(&c, A, "/documents", json!({"code": code})).await;
    assert_eq!(status, 200, "{doc}");
    let path = format!("/documents/{}", doc["id"].as_str().unwrap());
    let goals = json!({"at": [{"line": 2}]});
    assert_eq!(
        post(&c, B, &format!("{path}/goals"), goals.clone()).await.0,
        404
    );
    assert_eq!(post(&c, A, &format!("{path}/goals"), goals).await.0, 200);
    let edit = json!({"code": code, "revision": 1});
    assert_eq!(send(&c, B, Method::PATCH, &path, Some(edit)).await.0, 404);
    assert_eq!(send(&c, B, Method::DELETE, &path, None).await.0, 404);
    assert_eq!(send(&c, A, Method::DELETE, &path, None).await.0, 204);

    let (status, s) = post(&c, A, "/sessions", json!({"code": code})).await;
    assert_eq!(status, 200, "{s}");
    let state = s["states"][0]["id"].as_str().unwrap();
    let tactic = format!("/states/{state}/tactic");
    assert_eq!(post(&c, B, &tactic, json!({"tactic": "rfl"})).await.0, 404);
    assert_eq!(post(&c, A, &tactic, json!({"tactic": "rfl"})).await.0, 200);
    let check = format!("/sessions/{}/check", s["id"].as_str().unwrap());
    let done = json!({"code": "theorem t : 1 = 1 := by\n  rfl"});
    assert_eq!(post(&c, B, &check, done.clone()).await.0, 404);
    let (status, r) = post(&c, A, &check, done).await;
    assert_eq!((status, &r["ok"]), (200, &json!(true)), "{r}");

    // A job's token, read and cancelled in its scope only.
    let r = c
        .client
        .post(c.url("/check"))
        .header("prefer", "respond-async")
        .header("pisa-scope", A)
        .json(&json!({"code": "SLEEP 300\n#check Nat"}))
        .send()
        .await
        .unwrap();
    let job: Value = r.json().await.unwrap();
    let job = format!("/jobs/{}", job["id"].as_str().unwrap());
    assert_eq!(get(&c, B, &job).await.0, 404);
    assert_eq!(send(&c, B, Method::DELETE, &job, None).await.0, 404);
    let (status, r) = get(&c, A, &format!("{job}?wait=30")).await;
    let (status, r) = common::job_answer(status, r);
    assert_eq!((status, &r["ok"]), (200, &json!(true)), "{r}");
}

#[tokio::test(flavor = "multi_thread")]
async fn runs_keep_to_their_scope() {
    let c = Cluster::start(&[("w0", "v", 1)]).await;
    let spec = create(&c, A, json!({"code": SPEC})).await;
    let replaces = json!({"snapshot_id": id(&spec)});
    create(&c, A, json!({"code": PROOF, "replaces": replaces})).await;
    let against = format!("against={}", id(&spec));

    let (status, r) = get(&c, A, &format!("/snapshots/audit?{against}")).await;
    assert_eq!(status, 200, "{r}");
    assert_eq!(
        get(&c, B, &format!("/snapshots/audit?{against}")).await.0,
        404
    );
    assert_eq!(
        get(&c, B, &format!("/snapshots/export?{against}")).await.0,
        404
    );
    let (status, r) = post(&c, B, "/snapshots/settle", json!({"against": [id(&spec)]})).await;
    assert_eq!(status, 404, "{r}");
    let (status, r) = post(&c, B, "/snapshots/accept", json!({"against": [id(&spec)]})).await;
    assert_eq!(status, 404, "{r}");

    // An acceptance is read in its scope only.
    let (status, verdict) = post(&c, A, "/snapshots/accept", json!({"against": [id(&spec)]})).await;
    assert_eq!(status, 200, "{verdict}");
    let stored = format!("/snapshots/accept/{}", verdict["id"].as_str().unwrap());
    assert_eq!(get(&c, A, &stored).await.0, 200);
    assert_eq!(get(&c, B, &stored).await.0, 404);
    let by_spec = format!("/snapshots/accept?against={}", id(&spec));
    assert_eq!(
        get(&c, A, &by_spec).await.1["acceptances"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let (_, r) = get(&c, B, &by_spec).await;
    assert!(
        r["acceptances"].as_array().is_none_or(|a| a.is_empty()),
        "{r}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_only_group_reads_snapshots_and_changes_none() {
    let c = Cluster::start_beam(&[("w0", "v", 1)]).await;
    let mine = create(&c, A, json!({"code": SPEC})).await;
    let (shared, private) = published(&c).await;
    let path = format!("/snapshots/{}", id(&shared));
    assert_eq!(get(&c, A, &path).await.0, 404);

    // The public group reads it by id, in listings and with its dependents.
    let (status, r) = get(&c, A_PUBLIC, &path).await;
    assert_eq!((status, r["id"].as_str()), (200, Some(id(&shared))), "{r}");
    let private_path = format!("/snapshots/{}", id(&private));
    assert_eq!(get(&c, A_PUBLIC, &private_path).await.0, 404);
    let all = get(&c, A_PUBLIC, "/snapshots").await.1;
    assert_eq!(listed(&all), [id(&shared), id(&mine)]);
    let public = get(&c, A_PUBLIC, "/snapshots?label=public:true").await.1;
    assert_eq!(listed(&public), [id(&shared)]);
    let (status, r) = get(&c, A_PUBLIC, &format!("{path}/dependents")).await;
    assert_eq!(status, 200, "{r}");

    // Nothing changes it, or takes it as a run's spec.
    let before = (get(&c, B, &path).await, get(&c, "", "/snapshots").await);
    let relabel = json!({"labels": {"run": "2"}});
    assert_eq!(
        send(&c, A_PUBLIC, Method::PATCH, &path, Some(relabel))
            .await
            .0,
        404
    );
    assert_eq!(send(&c, A_PUBLIC, Method::DELETE, &path, None).await.0, 404);
    let verify = format!("{path}/verify");
    assert_eq!(post(&c, A_PUBLIC, &verify, json!({})).await.0, 404);
    let against = format!("against={}", id(&shared));
    let audit = format!("/snapshots/audit?{against}");
    assert_eq!(get(&c, B, &audit).await.0, 200);
    assert_eq!(get(&c, A_PUBLIC, &audit).await.0, 404);
    let export = format!("/snapshots/export?{against}");
    assert_eq!(get(&c, A_PUBLIC, &export).await.0, 404);
    let spec = json!({"against": [id(&shared)]});
    let (status, r) = post(&c, A_PUBLIC, "/snapshots/settle", spec.clone()).await;
    assert_eq!(status, 404, "{r}");
    let (status, r) = post(&c, A_PUBLIC, "/snapshots/accept", spec).await;
    assert_eq!(status, 404, "{r}");
    let replacing = json!({"code": PROOF, "replaces": {"snapshot_id": id(&shared)}});
    let (_, r) = post(&c, A_PUBLIC, "/snapshots", replacing).await;
    assert_eq!(r["check"]["error"]["kind"], "not_found", "{r}");
    assert!(r["snapshot"].is_null(), "{r}");
    let amending = json!({"code": SPEC, "amends": {"snapshot_id": id(&shared), "reason": "r"}});
    let header = shared["snapshot"]["header"].as_str().unwrap();
    let refuting = json!({
        "code": format!("{header}\n\ntheorem r : ¬ (1 = 2) := by decide"),
        "refutes": {"snapshot_id": id(&shared), "target": "shared1"},
    });
    for body in [amending, refuting] {
        let (_, r) = post(&c, A_PUBLIC, "/snapshots", body).await;
        assert_eq!(r["check"]["error"]["kind"], "not_found", "{r}");
        assert!(r["snapshot"].is_null(), "{r}");
    }
    let named = Some(json!({"snapshot_id": id(&shared)}));
    let (status, r) = send(&c, A_PUBLIC, Method::PUT, "/runs/taken", named).await;
    assert_eq!(status, 404, "{r}");
    let (theirs, ours) = (id(&shared), id(&mine));
    for (from, to) in [(theirs, ours), (ours, theirs)] {
        let rebuild = json!({"from": from, "to": to, "labels": {"run": "1"}});
        let (status, r) = post(&c, A_PUBLIC, "/snapshots/rebuild", rebuild).await;
        assert_eq!(status, 404, "{r}");
    }
    // A resubmit from or onto it is answered as one from or onto a snapshot
    // that doesn't exist: its `from` may be gone, and a `to` it can't change
    // amends nothing.
    let missing = format!("{}~{}", c.version("v"), "0".repeat(32));
    let missing = missing.as_str();
    let resubmit = |(from, to): (&str, &str)| json!({"from": from, "to": to});
    for (asked, gone) in [
        ((theirs, ours), (missing, ours)),
        ((ours, theirs), (ours, missing)),
    ] {
        let (status, r) = post(&c, A_PUBLIC, "/snapshots/resubmit", resubmit(asked)).await;
        let (_, g) = post(&c, A_PUBLIC, "/snapshots/resubmit", resubmit(gone)).await;
        assert_eq!(
            (status, &r["error"]["kind"]),
            (400, &g["error"]["kind"]),
            "{r}"
        );
        assert_eq!(g["error"]["kind"], "bad_request", "{g}");
    }
    let after = (get(&c, B, &path).await, get(&c, "", "/snapshots").await);
    assert_eq!(after, before);
    let (_, r) = get(&c, B, &path).await;
    assert_eq!(r["labels"], json!({"public": "true", "user": "b"}), "{r}");

    // Its module is imported, and `private`'s isn't.
    let on = |s: &Value, name: &str| {
        let header = s["snapshot"]["header"].as_str().unwrap();
        format!("{header}\n\nneeds {name}\ntheorem u : 1 = 1 := {name}")
    };
    let uses_shared = json!({"code": on(&shared, "shared1")});
    let (_, r) = post(&c, A, "/check", uses_shared.clone()).await;
    assert_eq!(r["error"]["kind"], "not_found", "{r}");
    let (_, r) = post(&c, A_PUBLIC, "/check", uses_shared.clone()).await;
    assert_eq!(r["ok"], true, "{r}");
    let batch = json!({"items": [uses_shared.clone()]});
    let (status, r) = post(&c, A, "/check/batch", batch.clone()).await;
    let kind = &r["results"][0]["error"]["kind"];
    assert_eq!((status, kind), (200, &json!("not_found")), "{r}");
    let (status, r) = post(&c, A_PUBLIC, "/check/batch", batch).await;
    assert_eq!((status, &r["results"][0]["ok"]), (200, &json!(true)), "{r}");
    let opened = json!({"code": format!("{header}\n\ntheorem u : 1 = 1 := by\n  sorry")});
    for at in ["/sessions", "/documents"] {
        let (status, r) = post(&c, A, at, opened.clone()).await;
        assert_eq!(
            (status, &r["error"]["kind"]),
            (404, &json!("not_found")),
            "{at}: {r}"
        );
        let (status, r) = post(&c, A_PUBLIC, at, opened.clone()).await;
        assert_eq!(status, 200, "{at}: {r}");
    }
    let uses_private = json!({"code": on(&private, "private1")});
    let (_, r) = post(&c, A_PUBLIC, "/check", uses_private).await;
    assert_eq!(r["error"]["kind"], "not_found", "{r}");
    let kept = create(&c, A_PUBLIC, uses_shared).await;
    assert_eq!(kept["snapshot"]["labels"], json!({"user": "a"}));

    // A check against it compares with it, and so does its worker when the
    // check is queued.
    let retyped = "import Foo\n\ntheorem shared1 : 2 = 2 := rfl";
    let check = json!({"code": retyped, "against": id(&shared)});
    let (status, r) = post(&c, A_PUBLIC, "/check", check.clone()).await;
    assert_eq!(status, 200, "{r}");
    assert_eq!(r["changes"][0]["was"], "shared1 : 1 = 1", "{r}");
    let r = c
        .client
        .post(c.url("/check"))
        .header("prefer", "respond-async")
        .header("pisa-scope", A_PUBLIC)
        .json(&check)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 202);
    let job: Value = r.json().await.unwrap();
    let job = format!("/jobs/{}?wait=30", job["id"].as_str().unwrap());
    let (status, r) = get(&c, A_PUBLIC, &job).await;
    let (status, r) = common::job_answer(status, r);
    assert_eq!(status, 200, "{r}");
    assert_eq!(r["changes"][0]["was"], "shared1 : 1 = 1", "{r}");
    let check = json!({"code": retyped, "against": id(&private)});
    assert_eq!(post(&c, A_PUBLIC, "/check", check).await.0, 404);
}

#[tokio::test(flavor = "multi_thread")]
async fn publishing_is_a_label() {
    let c = Cluster::start(&[("w0", "v", 1)]).await;
    let mine = create(&c, A_PUBLIC, json!({"code": SPEC})).await;
    let path = format!("/snapshots/{}", id(&mine));
    assert_eq!(get(&c, B_PUBLIC, &path).await.0, 404);
    let patch = |labels: Value| Some(json!({"labels": labels}));

    let publish = patch(json!({"public": "true"}));
    let (status, r) = send(&c, A_PUBLIC, Method::PATCH, &path, publish).await;
    assert_eq!(status, 200, "{r}");
    assert_eq!(get(&c, B_PUBLIC, &path).await.0, 200);
    // Its readers can't unpublish it.
    let hide = patch(json!({"public": null}));
    assert_eq!(
        send(&c, B_PUBLIC, Method::PATCH, &path, hide.clone())
            .await
            .0,
        404
    );
    let (status, r) = send(&c, A_PUBLIC, Method::PATCH, &path, hide).await;
    assert_eq!(status, 200, "{r}");
    assert_eq!(get(&c, B_PUBLIC, &path).await.0, 404);

    let user = patch(json!({"user": "b"}));
    let (status, r) = send(&c, A_PUBLIC, Method::PATCH, &path, user).await;
    assert_eq!(status, 400, "{r}");
}

#[tokio::test(flavor = "multi_thread")]
async fn names_and_keys_are_the_home_groups() {
    let c = Cluster::start(&[("w0", "v", 1)]).await;
    let (shared, _) = published(&c).await;
    // B's key `k` is not A's: the same create keeps a snapshot of A's.
    let keyed = json!({"code": SHARED, "key": "k", "name": "mine"});
    let mine = create(&c, A_PUBLIC, keyed).await;
    assert_ne!(id(&mine), id(&shared));
    assert_eq!(mine["snapshot"]["labels"], json!({"user": "a"}));
    let again = create(&c, A, json!({"code": SHARED, "key": "k"})).await;
    assert_eq!(id(&again), id(&mine));
    for scope in [A, A_PUBLIC] {
        let (status, r) = get(&c, scope, "/runs/mine").await;
        assert_eq!(status, 200, "{scope}: {r}");
        assert_eq!(r["snapshot_id"], id(&mine), "{scope}: {r}");
    }

    // B's run name is B's, though A reads the snapshot.
    let path = format!("/snapshots/{}", id(&shared));
    assert_eq!(get(&c, B, &path).await.1["run"], "shared");
    let (status, r) = get(&c, A_PUBLIC, &path).await;
    assert_eq!(status, 200, "{r}");
    assert!(r.get("run").is_none(), "{r}");
    assert_eq!(get(&c, A_PUBLIC, "/runs/shared").await.0, 404);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_scope_without_an_editable_group_only_reads() {
    let c = Cluster::start_beam(&[("w0", "v", 1)]).await;
    let (shared, _) = published(&c).await;
    create(&c, A, json!({"code": SPEC})).await;
    let all = get(&c, PUBLIC, "/snapshots").await.1;
    assert_eq!(listed(&all), [id(&shared)]);
    let path = format!("/snapshots/{}", id(&shared));
    assert_eq!(get(&c, PUBLIC, &path).await.0, 200);
    assert_eq!(get(&c, PUBLIC, "/runs/shared").await.0, 404);

    // It runs and keeps nothing.
    for path in ["/check", "/snapshots", "/sessions", "/documents"] {
        let (status, r) = post(&c, PUBLIC, path, json!({"code": PROOF})).await;
        assert_eq!(status, 403, "{path}: {r}");
        assert_eq!(r["error"]["kind"], "forbidden", "{path}: {r}");
    }
    let r = c
        .client
        .post(c.url("/check"))
        .header("prefer", "respond-async")
        .header("pisa-scope", PUBLIC)
        .json(&json!({"code": PROOF}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    // A batch reports it in each item.
    let batch = json!({"items": [{"code": PROOF}, {"code": SPEC}]});
    let (status, r) = post(&c, PUBLIC, "/check/batch", batch).await;
    assert_eq!(status, 200, "{r}");
    let results = r["results"].as_array().unwrap();
    assert_eq!(results.len(), 2, "{r}");
    for item in results {
        assert_eq!(item["error"]["kind"], "forbidden", "{r}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn sessions_documents_and_jobs_keep_to_editable_groups() {
    // A scope whose read-only group has B's labels, which reaches B's
    // snapshots and none of B's other records.
    let stranger = "user=a; readonly user=b";
    let c = Cluster::start_beam(&[("w0", "v", 1)]).await;
    let code = "theorem t : 1 = 1 := by\n  sorry";
    let (status, doc) = post(&c, B, "/documents", json!({"code": code})).await;
    assert_eq!(status, 200, "{doc}");
    let path = format!("/documents/{}", doc["id"].as_str().unwrap());
    let goals = json!({"at": [{"line": 2}]});
    let at = format!("{path}/goals");
    assert_eq!(post(&c, stranger, &at, goals.clone()).await.0, 404);
    let edit = json!({"code": code, "revision": 1});
    let (status, _) = send(&c, stranger, Method::PATCH, &path, Some(edit)).await;
    assert_eq!(status, 404);
    assert_eq!(send(&c, stranger, Method::DELETE, &path, None).await.0, 404);
    assert_eq!(post(&c, B, &at, goals).await.0, 200);

    let (status, s) = post(&c, B, "/sessions", json!({"code": code})).await;
    assert_eq!(status, 200, "{s}");
    let state = s["states"][0]["id"].as_str().unwrap();
    let tactic = format!("/states/{state}/tactic");
    let rfl = json!({"tactic": "rfl"});
    assert_eq!(post(&c, stranger, &tactic, rfl).await.0, 404);
    let check = format!("/sessions/{}/check", s["id"].as_str().unwrap());
    let done = json!({"code": "theorem t : 1 = 1 := by\n  rfl"});
    assert_eq!(post(&c, stranger, &check, done).await.0, 404);

    let r = c
        .client
        .post(c.url("/check"))
        .header("prefer", "respond-async")
        .header("pisa-scope", B)
        .json(&json!({"code": "SLEEP 300\n#check Nat"}))
        .send()
        .await
        .unwrap();
    let job: Value = r.json().await.unwrap();
    let job = format!("/jobs/{}", job["id"].as_str().unwrap());
    assert_eq!(get(&c, stranger, &job).await.0, 404);
    assert_eq!(send(&c, stranger, Method::DELETE, &job, None).await.0, 404);
    let (status, r) = get(&c, B, &format!("{job}?wait=30")).await;
    let (status, r) = common::job_answer(status, r);
    assert_eq!((status, &r["ok"]), (200, &json!(true)), "{r}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_malformed_scope_is_a_bad_request() {
    let c = Cluster::start(&[("w0", "v", 1)]).await;
    let nine: Vec<String> = (0..9).map(|i| format!("k{i}=1")).collect();
    for scope in ["user=a; readonly", "user=a; user=a", &nine.join("; ")] {
        let (status, r) = get(&c, scope, "/snapshots").await;
        assert_eq!(status, 400, "{scope}: {r}");
        assert_eq!(r["error"]["kind"], "bad_request", "{scope}: {r}");
    }
}
