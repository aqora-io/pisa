//! The query describer against a mock of the Anthropic Messages API: what it
//! sends, what it keeps, and how it gives up.

use std::sync::atomic::{AtomicU16, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use pisa_search::anthropic::Client;
use pisa_search::llm::Llm;
use pisa_search::query_describer::{NOT_DESCRIBED, QueryDescriber, prompt};
use serde_json::{Value, json};

#[derive(Default)]
struct Mock {
    calls: AtomicUsize,
    answered: AtomicUsize,
    delay_ms: AtomicU64,
    /// The status the next call fails with, if not 0.
    fail_with: AtomicU16,
    bodies: Mutex<Vec<Value>>,
}

async fn messages(
    State(mock): State<Arc<Mock>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let n = mock.calls.fetch_add(1, Ordering::SeqCst);
    mock.bodies.lock().unwrap().push(body.clone());
    tokio::time::sleep(Duration::from_millis(mock.delay_ms.load(Ordering::SeqCst))).await;
    mock.answered.fetch_add(1, Ordering::SeqCst);
    let status = mock.fail_with.swap(0, Ordering::SeqCst);
    if status != 0 {
        let error = json!({"error": {"message": "no"}});
        return Err((StatusCode::from_u16(status).unwrap(), Json(error)));
    }
    let answer = json!({"description": format!("Description {n}.")});
    Ok(Json(json!({
        "model": body["model"],
        "stop_reason": "end_turn",
        "content": [{"type": "text", "text": answer.to_string()}],
        "usage": {"input_tokens": 10, "output_tokens": 10},
    })))
}

async fn describer() -> (QueryDescriber, Arc<Mock>) {
    let mock = Arc::new(Mock::default());
    let app = axum::Router::new()
        .route("/v1/messages", axum::routing::post(messages))
        .with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let llm = Llm::Anthropic(Client::new(&url, "key".into()));
    (QueryDescriber::new(llm, "claude-haiku-5-5"), mock)
}

fn latex(t: &str) -> Option<String> {
    Some(prompt("LaTeX", t))
}

async fn until(f: impl Fn() -> bool) {
    for _ in 0..100 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("never happened");
}

#[tokio::test]
async fn a_request_carries_the_instructions_the_query_and_the_schema() {
    let (d, mock) = describer().await;
    let p = latex(r"\sum_{k} \binom{n}{k} = 2^n");
    let out = d.describe(std::slice::from_ref(&p)).await;
    assert_eq!(out, [Some(Ok("Description 0.".to_string()))]);
    assert_eq!(d.describe(&[None]).await, [None]);
    let body = mock.bodies.lock().unwrap()[0].clone();
    assert_eq!(body["model"], "claude-haiku-5-5");
    assert_eq!(body["messages"][0]["content"], p.unwrap());
    assert!(
        body["system"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("You rewrite queries")
    );
    assert_eq!(body["output_config"]["effort"], "low");
    let schema = &body["output_config"]["format"]["schema"];
    assert_eq!(schema["required"], json!(["description"]));
}

#[tokio::test]
async fn identical_queries_are_described_once() {
    let (d, mock) = describer().await;
    mock.delay_ms.store(300, Ordering::SeqCst);
    let p = latex("x^2 \\ge 0");
    let one = [p.clone()];
    let twice = [p.clone(), p];
    let outs = futures::future::join_all((0..5).map(|_| d.describe(&one))).await;
    let again = d.describe(&twice).await;
    for out in outs.iter().chain([&again]) {
        assert!(
            out.iter().all(|a| a == &Some(Ok("Description 0.".into()))),
            "{out:?}"
        );
    }
    assert_eq!(mock.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_slow_description_falls_back_and_is_kept_for_the_next_search() {
    let (mut d, mock) = describer().await;
    d.wait = Duration::from_millis(300);
    mock.delay_ms.store(1000, Ordering::SeqCst);
    let p = [latex("e^{i\\pi} + 1 = 0")];

    let started = Instant::now();
    let out = d.describe(&p).await;
    assert!(started.elapsed() < Duration::from_millis(900));
    let Some(Err(m)) = &out[0] else {
        panic!("{out:?}")
    };
    let why = &m.warning;
    assert!(
        why.starts_with(NOT_DESCRIBED) && why.contains("still being written"),
        "{why}"
    );
    // Asking again shortly gets it, as a late embedding's search says.
    assert!(m.late);

    until(|| mock.answered.load(Ordering::SeqCst) == 1).await;
    assert_eq!(d.describe(&p).await, [Some(Ok("Description 0.".into()))]);
    assert_eq!(mock.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_failed_description_is_not_kept() {
    let (d, mock) = describer().await;
    mock.fail_with.store(400, Ordering::SeqCst);
    let p = [latex("a < b")];
    let out = d.describe(&p).await;
    let Some(Err(m)) = &out[0] else {
        panic!("{out:?}")
    };
    let why = &m.warning;
    assert!(
        why.starts_with(NOT_DESCRIBED) && why.contains("400"),
        "{why}"
    );
    assert!(!m.late);
    assert_eq!(d.describe(&p).await, [Some(Ok("Description 1.".into()))]);
    assert_eq!(mock.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_hung_description_is_given_up_and_frees_its_turn() {
    let (d, mock) = describer().await;
    let mut d = d.with_max_running(1);
    d.timeout = Duration::from_millis(300);
    mock.delay_ms.store(5000, Ordering::SeqCst);
    let out = d.describe(&[latex("a = b")]).await;
    let Some(Err(m)) = &out[0] else {
        panic!("{out:?}")
    };
    assert!(m.warning.contains("no answer") && !m.late, "{m:?}");

    mock.delay_ms.store(0, Ordering::SeqCst);
    let out = d.describe(&[latex("b = c")]).await;
    assert!(matches!(&out[0], Some(Ok(_))), "{out:?}");
}

#[tokio::test]
async fn busy_describers_turn_queries_away() {
    let (d, mock) = describer().await;
    let mut d = d.with_max_running(2);
    d.wait = Duration::from_millis(300);
    mock.delay_ms.store(1000, Ordering::SeqCst);
    let out = d.describe(&[latex("a"), latex("b"), latex("c")]).await;
    let busy: Vec<_> = (out.iter().flatten())
        .filter(|a| {
            a.as_ref()
                .is_err_and(|m| m.warning.contains("already running"))
        })
        .collect();
    assert_eq!(busy.len(), 1, "{out:?}");
    assert_eq!(mock.calls.load(Ordering::SeqCst), 2);
}

/// Evaluation queues queries rather than turning them away.
#[tokio::test]
async fn a_queueing_describer_describes_every_query_in_turn() {
    let (d, mock) = describer().await;
    let mut d = d.with_max_running(1);
    d.queue = true;
    d.wait = Duration::from_secs(10);
    mock.delay_ms.store(100, Ordering::SeqCst);
    let out = d.describe(&[latex("a"), latex("b"), latex("c")]).await;
    assert!(out.iter().all(|a| matches!(a, Some(Ok(_)))), "{out:?}");
    assert_eq!(mock.calls.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn a_query_repeated_in_one_batch_is_described_once() {
    let (d, mock) = describer().await;
    let p = latex("y^2 \\ge 0");
    let out = d.describe(&[p.clone(), p.clone(), p]).await;
    assert!(
        out.iter().all(|a| a == &Some(Ok("Description 0.".into()))),
        "{out:?}"
    );
    assert_eq!(mock.calls.load(Ordering::SeqCst), 1);
}

/// Descriptions already written are still used while describing is paused.
#[tokio::test]
async fn a_paused_describer_still_uses_what_it_wrote() {
    let (d, mock) = describer().await;
    let written = latex("a");
    let out = d.describe(std::slice::from_ref(&written)).await;
    assert!(matches!(&out[0], Some(Ok(_))), "{out:?}");
    mock.fail_with.store(401, Ordering::SeqCst);
    d.describe(&[latex("b")]).await;
    let out = d.describe(&[written, latex("c")]).await;
    assert_eq!(out[0], Some(Ok("Description 0.".into())));
    assert!(
        matches!(&out[1], Some(Err(m)) if m.warning.contains("paused")),
        "{out:?}"
    );
    assert_eq!(mock.calls.load(Ordering::SeqCst), 2);
}

/// A key that the API refuses pauses describing, so that every formal query
/// doesn't wait for a call that can't work.
#[tokio::test]
async fn a_refused_key_pauses_describing() {
    let (d, mock) = describer().await;
    mock.fail_with.store(401, Ordering::SeqCst);
    let out = d.describe(&[latex("a")]).await;
    assert!(matches!(&out[0], Some(Err(_))), "{out:?}");
    let out = d.describe(&[latex("b")]).await;
    let Some(Err(m)) = &out[0] else {
        panic!("{out:?}")
    };
    assert!(m.warning.contains("paused") && !m.late, "{m:?}");
    assert_eq!(mock.calls.load(Ordering::SeqCst), 1);
}
