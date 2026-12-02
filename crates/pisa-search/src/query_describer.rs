//! Plain-English descriptions of formal queries, for the dense lane.
//!
//! A query written in LaTeX or Lean embeds far from the descriptions the
//! index embeds. With a model configured, such a query is described in a
//! sentence or two, and the dense lane embeds the description followed by the
//! query; the other lanes keep the query as written. On MathlibQR's LaTeX and
//! Lean-style queries this raised fused R@10 from 0.625 to 0.753
//! (`search/bench/2026-11-30`, experiment A).

use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lru::LruCache;
use pisa_protocol::search::Query;
use serde_json::{Value, json};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

use crate::engine::classify;
use crate::llm::{self, Completion, Llm, Request};

/// How long a search waits for its query's description: a call takes about
/// a second.
pub const WAIT: Duration = Duration::from_secs(2);
/// How long a description may take before it is given up, whether or not a
/// search still waits for it.
pub const TIMEOUT: Duration = Duration::from_secs(30);
/// Descriptions being written at once; past them, queries aren't described.
pub const MAX_RUNNING: usize = 16;
/// Descriptions kept, by prompt.
const KEPT: NonZeroUsize = NonZeroUsize::new(1024).unwrap();
/// How long describing stops after the model's API refuses the key.
const AUTH_PAUSE: Duration = Duration::from_secs(300);
/// The most characters of a description kept.
const MAX_CHARS: usize = 1000;

/// How every warning about a query that wasn't described starts.
pub const NOT_DESCRIBED: &str = "query not described; its dense lane embedded it as written";

/// The instructions, as in `search/bench/2026-11-30/scripts/describe_queries.py`.
const SYSTEM: &str = "\
You rewrite queries for a search engine over Lean 4 libraries of mathematics and physics \
(Mathlib, Physlib). A query names a result or definition someone is looking for, written in \
LaTeX or in Lean notation. Write one or two plain English sentences that say what the query is \
looking for, the way a textbook would state it: name the objects and structures involved and \
how they are related, in standard mathematical or physical terms rather than symbols. Keep every \
hypothesis the query states and add none it doesn't. A Lean proof goal lists hypotheses above \
`⊢` and the statement to prove after it: describe the statement, with the hypotheses it needs. \
Write the statement itself, starting with the mathematics, as in \"The composition of two open \
immersions of schemes is an open immersion.\" Never mention the query, the goal or what is asked. \
Don't guess Lean declaration names, and don't prove, judge or answer the query. Output only the \
sentences.";

/// How `q` is written, if it is a query to describe: one in LaTeX or Lean,
/// that brings no description of its own. Goals aren't described: describing
/// them barely helped premise search (+0.012 R@10) and would slow every goal
/// search by a model call.
pub fn describe_format(q: &Query) -> Option<&'static str> {
    if field(&q.description).is_some() || field(&q.goal).is_some() {
        return None;
    }
    let text = field(&q.text);
    let kind = text.map(classify);
    if kind == Some("lean") && text.is_some_and(|t| t.contains('⊢') || t.contains("|-")) {
        return None;
    }
    if field(&q.pattern).is_some() || kind == Some("lean") {
        return Some("Lean notation");
    }
    if field(&q.latex).is_some() || kind == Some("latex") {
        return Some("LaTeX");
    }
    match text {
        Some(t) if kind == Some("nl") && looks_formal(t) => Some(if t.matches('$').count() >= 2 {
            "LaTeX"
        } else {
            "Lean notation"
        }),
        _ => None,
    }
}

/// A field's text, blank counting as absent.
fn field(f: &Option<String>) -> Option<&str> {
    f.as_deref().map(str::trim).filter(|t| !t.is_empty())
}

/// Whether prose is mostly formula: code in backticks that is an expression
/// (prose that only names declarations in backticks isn't), math between
/// dollar signs, or math symbols among few words.
fn looks_formal(t: &str) -> bool {
    let code_is_expression =
        t.matches('`').count() >= 2 && t.split('`').skip(1).step_by(2).any(is_expression);
    if code_is_expression || t.matches('$').count() >= 2 {
        return true;
    }
    if !t.chars().any(is_math_symbol) {
        return false;
    }
    let tokens: Vec<&str> = t.split_whitespace().collect();
    let words = tokens.iter().filter(|w| is_word(w)).count();
    words * 2 < tokens.len()
}

fn is_math_symbol(c: char) -> bool {
    matches!(c as u32, 0x2190..=0x21FF | 0x2200..=0x22FF | 0x27C0..=0x27FF | 0x2980..=0x2AFF)
        || "=<>^|×•‖".contains(c)
}

/// Whether code is more than a name: it has an operator, a symbol, a space
/// or brackets.
fn is_expression(code: &str) -> bool {
    code.chars()
        .any(|c| !(c.is_alphanumeric() || "._'!?".contains(c)))
}

fn is_word(w: &str) -> bool {
    let w = w.trim_matches(|c: char| ",.;:?!()\"'".contains(c));
    w.len() >= 2 && w.chars().all(|c| c.is_ascii_alphabetic())
}

/// What the model is asked about a query written in `format`.
pub fn prompt(format: &str, dense_text: &str) -> String {
    format!("Format: {format}\n<query>\n{dense_text}\n</query>")
}

/// What the dense lane embeds for a query described as `description`.
pub fn with_description(description: &str, dense_text: &str) -> String {
    format!("{description}\n{dense_text}")
}

/// Why a query has no description.
#[derive(Debug, Clone, PartialEq)]
pub struct Missing {
    /// What the query's result says, starting with [`NOT_DESCRIBED`].
    pub warning: String,
    /// Whether the description is still being written and asking again
    /// shortly will use it.
    pub late: bool,
}

impl Missing {
    fn new(why: impl std::fmt::Display, late: bool) -> Missing {
        Missing {
            warning: format!("{NOT_DESCRIBED}: {why}"),
            late,
        }
    }
}

/// A description, or why there is none, once the model has answered.
type Answer = Option<Result<String, Missing>>;

/// A kept description, or the call that will bring it.
pub enum Slot {
    Ready(String),
    Pending(watch::Receiver<Answer>),
}

/// Describes formal queries with a model, keeping what it wrote.
#[derive(Clone)]
pub struct QueryDescriber {
    llm: Arc<Llm>,
    model: Arc<str>,
    system: Arc<[String]>,
    schema: Arc<Value>,
    /// Descriptions by prompt, and the calls writing them.
    pub cache: Arc<Mutex<LruCache<String, Slot>>>,
    running: Arc<Semaphore>,
    max_running: usize,
    /// Until when describing is paused, after the API refused the key.
    paused: Arc<Mutex<Option<Instant>>>,
    /// How long a search waits for a description ([`WAIT`]).
    pub wait: Duration,
    /// How long a call may take ([`TIMEOUT`]).
    pub timeout: Duration,
    /// Whether queries wait for a turn when [`MAX_RUNNING`] are being
    /// described, as evaluation wants, instead of going undescribed.
    pub queue: bool,
}

impl QueryDescriber {
    pub fn new(llm: Llm, model: &str) -> QueryDescriber {
        QueryDescriber {
            llm: Arc::new(llm),
            model: model.into(),
            system: Arc::new([SYSTEM.to_string()]),
            schema: Arc::new(json!({
                "type": "object",
                "properties": {"description": {"type": "string"}},
                "required": ["description"],
                "additionalProperties": false,
            })),
            cache: Arc::new(Mutex::new(LruCache::new(KEPT))),
            running: Arc::new(Semaphore::new(MAX_RUNNING)),
            max_running: MAX_RUNNING,
            paused: Arc::default(),
            wait: WAIT,
            timeout: TIMEOUT,
            queue: false,
        }
    }

    /// The same, describing at most `n` queries at once.
    pub fn with_max_running(mut self, n: usize) -> QueryDescriber {
        self.running = Arc::new(Semaphore::new(n));
        self.max_running = n;
        self
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    /// Each prompt's description, or why it has none, within [`Self::wait`];
    /// `None` where there is no prompt. A description still being written
    /// when the wait ends is kept for the next search that asks.
    pub async fn describe(&self, prompts: &[Option<String>]) -> Vec<Answer> {
        let mut out: Vec<Answer> = vec![None; prompts.len()];
        // Paused, nothing new is asked; what was written is still used.
        let paused = (self.paused.lock().unwrap()).is_some_and(|until| Instant::now() < until);
        let deadline = tokio::time::Instant::now() + self.wait;
        let mut waits = Vec::new();
        {
            let mut cache = self.cache.lock().unwrap();
            for (i, p) in prompts.iter().enumerate() {
                let Some(p) = p else { continue };
                match cache.get(p) {
                    Some(Slot::Ready(d)) => {
                        out[i] = Some(Ok(d.clone()));
                        continue;
                    }
                    // A closed channel's call is gone without an answer.
                    Some(Slot::Pending(rx)) if rx.has_changed().is_ok() => {
                        waits.push((i, rx.clone()));
                        continue;
                    }
                    _ => {}
                }
                if paused {
                    let why = "describing is paused, the model's API refused the key";
                    out[i] = Some(Err(Missing::new(why, false)));
                    continue;
                }
                let permit = if self.queue {
                    None
                } else {
                    match self.running.clone().try_acquire_owned() {
                        Ok(permit) => Some(permit),
                        Err(_) => {
                            let why = format!(
                                "{} query descriptions are already running",
                                self.max_running
                            );
                            out[i] = Some(Err(Missing::new(why, false)));
                            continue;
                        }
                    }
                };
                let (tx, rx) = watch::channel(None);
                cache.put(p.clone(), Slot::Pending(rx.clone()));
                waits.push((i, rx));
                tokio::spawn(self.clone().run(p.clone(), tx, permit));
            }
        }
        for (i, mut rx) in waits {
            let answered = tokio::time::timeout_at(deadline, rx.wait_for(Option::is_some)).await;
            out[i] = Some(match answered {
                Ok(Ok(answer)) => answer.clone().expect("waited for an answer"),
                Ok(Err(_)) => Err(Missing::new("its description was abandoned", false)),
                Err(_) => Err(Missing::new(
                    format!(
                        "the description was still being written after {} s; ask again shortly to include it",
                        self.wait.as_secs_f64()
                    ),
                    true,
                )),
            });
        }
        out
    }

    /// Asks the model for `prompt`'s description and keeps it; a failure
    /// isn't kept, so the next search asks again. Neither the prompt nor the
    /// description is logged.
    async fn run(
        self,
        prompt: String,
        tx: watch::Sender<Answer>,
        permit: Option<OwnedSemaphorePermit>,
    ) {
        let _permit = match permit {
            Some(p) => p,
            None => (self.running.clone().acquire_owned().await).expect("never closed"),
        };
        let req = Request {
            model: &self.model,
            effort: "low",
            max_tokens: 1024,
            system: &self.system,
            prompt: &prompt,
            schema: &self.schema,
        };
        let answer = match tokio::time::timeout(self.timeout, self.llm.complete(&req)).await {
            Ok(Ok(c)) => read_answer(&c),
            Ok(Err(e)) => {
                if matches!(e, llm::Error::Auth { .. }) {
                    *self.paused.lock().unwrap() = Some(Instant::now() + AUTH_PAUSE);
                }
                Err(e.to_string())
            }
            Err(_) => Err(format!("no answer in {} s", self.timeout.as_secs_f64())),
        };
        {
            let mut cache = self.cache.lock().unwrap();
            match &answer {
                Ok(d) => {
                    cache.put(prompt, Slot::Ready(d.clone()));
                }
                Err(e) => {
                    tracing::warn!(model = %self.model, "describing a query failed: {e}");
                    // A newer call's entry stays.
                    if let Some(Slot::Pending(rx)) = cache.peek(&prompt)
                        && rx.same_channel(&tx.subscribe())
                    {
                        cache.pop(&prompt);
                    }
                }
            }
        }
        tx.send_replace(Some(answer.map_err(|e| Missing::new(e, false))));
    }
}

/// The description in a model's answer, or why there is none.
fn read_answer(c: &Completion) -> Result<String, String> {
    if let Some(why) = &c.stopped {
        return Err(format!("the model stopped: {why}"));
    }
    let v: Value = serde_json::from_str(&c.text).map_err(|e| format!("unreadable answer: {e}"))?;
    let d = (v["description"].as_str().map(str::trim))
        .filter(|d| !d.is_empty())
        .ok_or("an empty description")?;
    Ok(d.chars().take(MAX_CHARS).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn text(t: &str) -> Query {
        Query {
            text: Some(t.into()),
            ..Default::default()
        }
    }

    /// Formal queries are described, in the format they are written in;
    /// plain words, names, goals and queries that bring a description are
    /// not.
    #[test]
    fn formal_queries_are_described() {
        let latex = Query {
            latex: Some(r"\sum_{k=0}^{n} \binom{n}{k} = 2^n".into()),
            ..Default::default()
        };
        assert_eq!(describe_format(&latex), Some("LaTeX"));
        assert_eq!(
            describe_format(&text(r"a poset with binary $\sqcup$ and $\sqcap$")),
            Some("LaTeX")
        );
        assert_eq!(
            describe_format(&text(r"\int_0^1 x^2 \, dx = 1/3")),
            Some("LaTeX")
        );
        // MathlibQR's `q1a_lean` style, which `classify` reads as prose.
        assert_eq!(
            describe_format(&text("a poset with `⊔` and `⊓`")),
            Some("Lean notation")
        );
        assert_eq!(
            describe_format(&text("a pair `f g` with `f a ≤ b ↔ a ≤ g b`")),
            Some("Lean notation")
        );
        assert_eq!(
            describe_format(&text("paracompact + Hausdorff ⇒ T4")),
            Some("Lean notation")
        );
        assert_eq!(describe_format(&text("x := y + 1")), Some("Lean notation"));
        let pattern = Query {
            pattern: Some("?a * ?b = ?b * ?a".into()),
            ..Default::default()
        };
        assert_eq!(describe_format(&pattern), Some("Lean notation"));

        // Code that is an expression, not only a name.
        assert_eq!(
            describe_format(&text("`Finset.card` of `Finset.range n` is `n`")),
            Some("Lean notation")
        );

        for q in [
            // Prose that only names declarations, as agents write it.
            text("lemmas relating `Finset.sum` and `Finset.prod`"),
            text("the `Real.sqrt` of a square"),
            text("the trace of the identity matrix equals the dimension"),
            text("π-system generating a σ-algebra"),
            text("the composition f∘g of two continuous maps is continuous"),
            text("Nat.add_comm"),
            Query {
                name: Some("Nat.add_comm".into()),
                ..Default::default()
            },
            Query {
                goal: Some("x : ℝ\nh : 0 ≤ x\n⊢ √(x * x) = x".into()),
                ..Default::default()
            },
            text("h : 0 ≤ x ⊢ √(x * x) = x"),
            Query {
                description: Some("the binomial theorem summed".into()),
                ..latex.clone()
            },
        ] {
            assert_eq!(describe_format(&q), None, "{q:?}");
        }
        // A blank description doesn't count.
        let blank = Query {
            description: Some("  ".into()),
            ..latex
        };
        assert_eq!(describe_format(&blank), Some("LaTeX"));
    }

    #[test]
    fn the_prompt_and_the_described_text() {
        assert_eq!(
            prompt("LaTeX", "a^2 + b^2 = c^2"),
            "Format: LaTeX\n<query>\na^2 + b^2 = c^2\n</query>"
        );
        assert_eq!(
            with_description("The Pythagorean theorem.", "a^2 + b^2 = c^2"),
            "The Pythagorean theorem.\na^2 + b^2 = c^2"
        );
    }

    fn completion(text: &str, stopped: Option<&str>) -> Completion {
        Completion {
            model: "m".into(),
            text: text.into(),
            stopped: stopped.map(String::from),
            usage: Default::default(),
            cost: None,
        }
    }

    /// An answer is its trimmed description, clipped; anything else is why
    /// there is none.
    #[test]
    fn answers_are_read_or_refused() {
        let ok = completion(r#"{"description": "  A lattice.  "}"#, None);
        assert_eq!(read_answer(&ok), Ok("A lattice.".into()));
        let long = completion(&json!({"description": "x".repeat(5000)}).to_string(), None);
        assert_eq!(read_answer(&long).unwrap().chars().count(), MAX_CHARS);
        for bad in [
            completion(r#"{"description": " "}"#, None),
            completion("not json", None),
            completion(r#"{"description": "A lattice."}"#, Some("max_tokens")),
        ] {
            assert!(read_answer(&bad).is_err(), "{}", bad.text);
        }
    }
}
