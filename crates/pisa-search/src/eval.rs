//! Retrieval quality on evaluation sets: MathlibQR (LeanSearch v2's
//! benchmark, Apache-2.0: 200 Mathlib declarations, each with up to six
//! query styles) and the sets in `search/eval/sets/`.
//!
//! Answers name declarations; they are mapped onto the index by name,
//! following deprecation redirects, and dropped when missing.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use pisa_protocol::search::{Hit, Query, Resolution, SnapshotScope};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::engine::Lanes;
use crate::engine::{Engine, Weights, parse};
use crate::query_describer::{NOT_DESCRIBED, with_description};

pub const MATHLIB_QR_URL: &str = "https://raw.githubusercontent.com/frenzymath/LeanSearch-v2/94f4888cbaf9f4322535755f86cbac690ec18080/benchmark/MathlibQR.json";

/// The query styles, as named in MathlibQR.
pub const STYLES: [&str; 6] = [
    "q1a_lean",
    "q1b_latex",
    "q1c_natural",
    "q2_slogan",
    "q3_nickname",
    "q4_special_case",
];

/// An evaluation set: queries, each with the declarations it should find.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Set {
    pub name: String,
    /// Where the queries and answers come from, and what to keep in mind.
    #[serde(default)]
    pub about: String,
    pub items: Vec<Item>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Item {
    pub id: String,
    /// The report's row: how the query is written, and where from.
    pub style: String,
    pub split: Split,
    pub query: Query,
    /// The declarations it should find; none for a statement the index
    /// holds no counterpart of.
    #[serde(default)]
    pub answers: Vec<String>,
    /// Left out of the hits before ranking, e.g. the theorem whose
    /// premises are asked for.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
    /// Where the query was taken from: a paper, a registry entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// Half of a set to tune weights on, and half to report them on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Split {
    Dev,
    Test,
}

/// The split of an item, from its id: stable across runs and machines.
pub fn split_of(id: &str) -> Split {
    if Sha256::digest(id.as_bytes())[0] & 1 == 0 {
        Split::Dev
    } else {
        Split::Test
    }
}

/// MathlibQR's items as published.
#[derive(Debug, Deserialize)]
struct QrItem {
    full_name: String,
    #[serde(flatten)]
    queries: BTreeMap<String, serde_json::Value>,
}

/// MathlibQR as a set: one item per non-empty style, sent as `text`, split
/// by the target so that every style of a target is on one side.
fn from_mathlib_qr(items: Vec<QrItem>) -> Set {
    let mut out = Vec::new();
    for item in items {
        for style in STYLES {
            let Some(text) = (item.queries.get(style))
                .and_then(|q| q.as_str())
                .filter(|q| !q.trim().is_empty())
            else {
                continue;
            };
            out.push(Item {
                id: format!("{}#{style}", item.full_name),
                style: style.to_string(),
                split: split_of(&item.full_name),
                query: Query {
                    text: Some(text.to_string()),
                    ..Default::default()
                },
                answers: vec![item.full_name.clone()],
                exclude: Vec::new(),
                source: None,
            });
        }
    }
    Set {
        name: "MathlibQR".into(),
        about: "LeanSearch v2's benchmark: Mathlib v4.28 declarations, each \
                asked for in up to six styles, all sent as text."
            .into(),
        items: out,
    }
}

/// MathlibQR from `path`, downloaded from the pinned commit if absent.
pub async fn mathlib_qr(path: &Path) -> anyhow::Result<Set> {
    if !path.exists() {
        let text = reqwest::get(MATHLIB_QR_URL)
            .await?
            .error_for_status()?
            .text()
            .await?;
        std::fs::write(path, text)?;
    }
    Ok(from_mathlib_qr(serde_json::from_slice(&std::fs::read(
        path,
    )?)?))
}

pub fn read_set(path: &Path) -> anyhow::Result<Set> {
    Ok(serde_json::from_slice(&std::fs::read(path)?)?)
}

/// A set as JSON with one item a line, so that changes read as lines.
pub fn write_set(set: &Set) -> anyhow::Result<String> {
    let mut out = format!(
        "{{\"name\": {},\n\"about\": {},\n\"items\": [\n",
        serde_json::to_string(&set.name)?,
        serde_json::to_string(&set.about)?
    );
    let default_limit = Query::default().limit;
    for (i, item) in set.items.iter().enumerate() {
        let mut value = serde_json::to_value(item)?;
        if let Some(query) = value.get_mut("query").and_then(|q| q.as_object_mut())
            && query.get("limit") == Some(&default_limit.into())
        {
            query.remove("limit");
        }
        out.push_str(&serde_json::to_string(&value)?);
        out.push_str(if i + 1 < set.items.len() { ",\n" } else { "\n" });
    }
    out.push_str("]}\n");
    Ok(out)
}

/// Each answer as the index has it: a deprecated name as its replacement,
/// as search folds aliases into their replacements; `None` when missing.
fn map_answers(answers: &[String], found: &HashMap<String, Resolution>) -> Vec<Option<String>> {
    (answers.iter())
        .map(|a| {
            let r = found.get(a).filter(|r| r.exists)?;
            Some(r.deprecated_to.clone().unwrap_or_else(|| a.clone()))
        })
        .collect()
}

/// The rank of each answer among `hits` once `exclude` is left out, counting
/// a hit for its `to_additive` counterpart too, as search folds the two.
fn ranks(answers: &[String], hits: &[Hit], exclude: &[String]) -> Vec<Option<usize>> {
    let kept: Vec<&Hit> = hits.iter().filter(|h| !exclude.contains(&h.name)).collect();
    (answers.iter())
        .map(|a| {
            let at = kept.iter().position(|h| {
                h.name == *a || h.flags.additive_sibling.as_deref() == Some(a.as_str())
            })?;
            Some(at + 1)
        })
        .collect()
}

#[derive(Debug, Default, Clone, Copy)]
pub struct Metrics {
    pub queries: usize,
    pub r1: f64,
    pub r5: f64,
    pub r10: f64,
    pub r50: f64,
    pub mrr: f64,
    pub ndcg10: f64,
}

/// Ranks past this count as not found, so that reports compare whatever
/// `--limit` their runs asked for: the most hits a search returns.
const COUNTED: usize = 50;

impl Metrics {
    /// One query, by the rank of each of its answers: R@k is the share of
    /// answers in the first k hits (for one answer, whether it is there),
    /// MRR is at the first answer found, and nDCG@10 is against the best
    /// ranking its answers allow.
    fn add(&mut self, ranks: &[Option<usize>]) {
        let ranks: Vec<Option<usize>> = (ranks.iter())
            .map(|r| r.filter(|r| *r <= COUNTED))
            .collect();
        self.queries += 1;
        let n = ranks.len().max(1) as f64;
        let within =
            |k: usize| ranks.iter().filter(|r| r.is_some_and(|r| r <= k)).count() as f64 / n;
        self.r1 += within(1);
        self.r5 += within(5);
        self.r10 += within(10);
        self.r50 += within(50);
        if let Some(first) = ranks.iter().flatten().min() {
            self.mrr += 1.0 / *first as f64;
        }
        let gain = |r: usize| 1.0 / (r as f64 + 1.0).log2();
        let dcg: f64 = ranks
            .iter()
            .flatten()
            .filter(|r| **r <= 10)
            .map(|r| gain(*r))
            .sum();
        let ideal: f64 = (1..=ranks.len().min(10)).map(gain).sum();
        if ideal > 0.0 {
            self.ndcg10 += dcg / ideal;
        }
    }

    fn finish(mut self) -> Self {
        let n = self.queries.max(1) as f64;
        for v in [
            &mut self.r1,
            &mut self.r5,
            &mut self.r10,
            &mut self.r50,
            &mut self.mrr,
            &mut self.ndcg10,
        ] {
            *v /= n;
        }
        self
    }
}

/// How a description written for a query, apart from the set, is used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Describe {
    /// The dense lane embeds the description instead of the query.
    Dense,
    /// The dense lane embeds the description, then the query.
    DenseAndQuery,
    /// The description is sent as the query's `description` field.
    Field,
    /// The engine's query describer writes the description, as a server's
    /// would.
    #[value(skip)]
    Served,
}

impl Describe {
    /// What a configuration's label gets.
    pub fn suffix(self) -> &'static str {
        match self {
            Describe::Dense => "+desc",
            Describe::DenseAndQuery => "+desc+orig",
            Describe::Field => "+desc-field",
            Describe::Served => "+described",
        }
    }
}

/// The query to send for `query` with `description` used as `how` says, and
/// the dense lane's text when it replaces the one the query makes.
pub fn described(query: &Query, description: &str, how: Describe) -> (Query, Option<String>) {
    match how {
        Describe::Dense => (query.clone(), Some(description.to_string())),
        Describe::DenseAndQuery => (
            query.clone(),
            Some(with_description(description, &parse(query).dense_text)),
        ),
        Describe::Served => (query.clone(), None),
        Describe::Field => (
            Query {
                description: Some(description.to_string()),
                ..query.clone()
            },
            None,
        ),
    }
}

/// One query's outcome under one configuration, for comparing
/// configurations query by query.
#[derive(Debug, Serialize)]
pub struct Record {
    pub set: String,
    pub config: String,
    pub id: String,
    pub style: String,
    pub split: Split,
    /// The answers as the index has them.
    pub answers: Vec<String>,
    pub exclude: Vec<String>,
    pub ranks: Vec<Option<usize>>,
    pub hits: Vec<RecordHit>,
}

#[derive(Debug, Serialize)]
pub struct RecordHit {
    pub name: String,
    /// The `to_additive` counterpart folded into the hit.
    pub sibling: Option<String>,
    pub score: f64,
}

fn record(set: &str, config: &str, item: &Item, answers: &[String], hits: &[Hit]) -> Record {
    Record {
        set: set.to_string(),
        config: config.to_string(),
        id: item.id.clone(),
        style: item.style.clone(),
        split: item.split,
        answers: answers.to_vec(),
        exclude: item.exclude.clone(),
        ranks: ranks(answers, hits, &item.exclude),
        hits: (hits.iter())
            .map(|h| RecordHit {
                name: h.name.clone(),
                sibling: h.flags.additive_sibling.clone(),
                score: h.score,
            })
            .collect(),
    }
}

pub struct Report {
    pub set: String,
    pub split: Option<Split>,
    /// Items with at least one answer in this index.
    pub scored: usize,
    /// Items whose answers are all missing from this index, or that have none.
    pub unanswered: Vec<String>,
    /// Answers missing from this index.
    pub missing: Vec<String>,
    /// (lanes label, style or "all") → metrics.
    pub rows: BTreeMap<(String, String), Metrics>,
    /// Each scored item's record under each configuration.
    pub records: Vec<Record>,
    /// Searches under `+described` whose query the describer didn't
    /// describe, though it should have.
    pub not_described: usize,
}

/// A way to run a set: its label, lanes and weights, and how each query's
/// written description is used, if at all.
pub type Config = (String, Lanes, Weights, Option<Describe>);

/// Queries sent per search request.
const BATCH: usize = 64;

/// Runs every item of `set` in `split` (all when `None`) under each
/// configuration, each query asking for the engine's `max_limit` hits.
/// With `descriptions` (written descriptions by item id), only the items
/// that have one are run.
pub async fn run(
    engine: &mut Engine,
    set: &Set,
    split: Option<Split>,
    configs: &[Config],
    descriptions: Option<&HashMap<String, String>>,
) -> anyhow::Result<Report> {
    let items: Vec<&Item> = (set.items.iter())
        .filter(|i| split.is_none_or(|s| i.split == s))
        .filter(|i| descriptions.is_none_or(|d| d.contains_key(&i.id)))
        .collect();
    let mut names: Vec<String> = items.iter().flat_map(|i| i.answers.clone()).collect();
    names.sort();
    names.dedup();
    let mut found = HashMap::new();
    for chunk in names.chunks(BATCH) {
        for r in engine.resolve(chunk, &SnapshotScope::None).await? {
            found.insert(r.name.clone(), r);
        }
    }
    let mut missing: Vec<String> = Vec::new();
    let mut unanswered = Vec::new();
    let mut scored: Vec<(&Item, Vec<String>)> = Vec::new();
    for item in items {
        let mut answers: Vec<String> = Vec::new();
        for (name, mapped) in item.answers.iter().zip(map_answers(&item.answers, &found)) {
            match mapped {
                Some(m) if !answers.contains(&m) => answers.push(m),
                Some(_) => {}
                None if !missing.contains(name) => missing.push(name.clone()),
                None => {}
            }
        }
        if answers.is_empty() {
            unanswered.push(item.id.clone());
        } else {
            scored.push((item, answers));
        }
    }
    let mut rows: BTreeMap<(String, String), Metrics> = BTreeMap::new();
    let mut records = Vec::new();
    let mut not_described = 0;
    // The engine's describer serves `+described` configurations only.
    let describer = engine.query_describer.take();
    for (label, lanes, weights, describe) in configs {
        engine.weights = weights.clone();
        let served = *describe == Some(Describe::Served);
        engine.query_describer = describer.clone().filter(|_| served);
        for chunk in scored.chunks(BATCH) {
            let (queries, dense): (Vec<Query>, Vec<Option<String>>) = chunk
                .iter()
                .map(|(item, _)| {
                    let query = Query {
                        limit: engine.max_limit,
                        ..item.query.clone()
                    };
                    let written = descriptions.and_then(|d| d.get(&item.id));
                    match (describe, written) {
                        (Some(Describe::Served), _) => (query, None),
                        (Some(how), Some(text)) => described(&query, text, *how),
                        _ => (query, None),
                    }
                })
                .unzip();
            let results = engine.search_batch_with(&queries, *lanes, &dense).await?;
            for ((item, answers), r) in chunk.iter().zip(results) {
                if served && r.warnings.iter().any(|w| w.starts_with(NOT_DESCRIBED)) {
                    not_described += 1;
                }
                let rec = record(&set.name, label, item, answers, &r.hits);
                for key in [item.style.as_str(), "all"] {
                    rows.entry((label.clone(), key.to_string()))
                        .or_default()
                        .add(&rec.ranks);
                }
                records.push(rec);
            }
        }
    }
    engine.query_describer = describer;
    let rows = rows.into_iter().map(|(k, m)| (k, m.finish())).collect();
    Ok(Report {
        set: set.name.clone(),
        split,
        scored: scored.len(),
        unanswered,
        missing,
        rows,
        records,
        not_described,
    })
}

/// Names listed in a report line, the rest counted.
const LISTED: usize = 20;

fn listed(names: &[String]) -> String {
    let mut out = names
        .iter()
        .take(LISTED)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if names.len() > LISTED {
        out.push_str(&format!(" and {} more", names.len() - LISTED));
    }
    out
}

impl Report {
    pub fn markdown(&self, env_id: &str) -> String {
        let split = match self.split {
            Some(Split::Dev) => ", dev split",
            Some(Split::Test) => ", test split",
            None => "",
        };
        let mut out = format!(
            "# {} ({env_id}{split})\n\n{} of {} queries have an answer in this index.",
            self.set,
            self.scored,
            self.scored + self.unanswered.len(),
        );
        if !self.unanswered.is_empty() {
            out.push_str(&format!(" Without one: {}.", listed(&self.unanswered)));
        }
        if !self.missing.is_empty() {
            out.push_str(&format!(
                " Answers missing from this index: {}.",
                listed(&self.missing)
            ));
        }
        if self.not_described > 0 {
            out.push_str(&format!(
                " {} searches under `+described` went undescribed.",
                self.not_described
            ));
        }
        out.push_str(
            "\n\n| Lanes | Style | Queries | R@1 | R@5 | R@10 | R@50 | MRR | nDCG@10 |\n\
             | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |\n",
        );
        for ((lanes, style), m) in &self.rows {
            out.push_str(&format!(
                "| {lanes} | {style} | {} | {:.3} | {:.3} | {:.3} | {:.3} | {:.3} | {:.3} |\n",
                m.queries, m.r1, m.r5, m.r10, m.r50, m.mrr, m.ndcg10
            ));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    /// The shipped set of findings reads, and each item sits on the split
    /// its id says.
    #[test]
    fn the_mathlib_findings_set_reads() {
        let text = include_str!("../../../search/eval/sets/mathlib-findings.json");
        let set: Set = serde_json::from_str(text).unwrap();
        assert_eq!(set.name, "mathlib-findings");
        assert_eq!(set.items.len(), 2);
        for item in &set.items {
            assert_eq!(item.split, split_of(&item.id), "{}", item.id);
            assert_eq!(item.query.libraries, ["Mathlib"], "{}", item.id);
            assert!(!item.answers.is_empty(), "{}", item.id);
        }
        assert_eq!(set.items[0].answers, ["Real.log_div_log", "Real.logb"]);
        assert_eq!(set.items[1].answers, ["Real.logb_le_logb_of_le"]);
    }

    use super::*;
    use pisa_protocol::search::Flags;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn metrics_average_over_queries() {
        let mut m = Metrics::default();
        m.add(&[Some(1)]);
        m.add(&[Some(4)]);
        m.add(&[None]);
        let m = m.finish();
        assert_eq!(m.queries, 3);
        assert!(close(m.r1, 1.0 / 3.0));
        assert!(close(m.r5, 2.0 / 3.0));
        assert!(close(m.mrr, (1.0 + 0.25) / 3.0));
        let ndcg = (1.0 + 1.0 / 5f64.log2()) / 3.0;
        assert!(close(m.ndcg10, ndcg), "{}", m.ndcg10);
    }

    /// Metrics count the first 50 hits only, however many a run asks for,
    /// so that a report with a larger `--limit` compares with the others.
    #[test]
    fn metrics_ignore_ranks_past_fifty() {
        let mut m = Metrics::default();
        m.add(&[Some(60)]);
        m.add(&[Some(50)]);
        let m = m.finish();
        assert!(close(m.mrr, 1.0 / 50.0 / 2.0), "{}", m.mrr);
        assert!(close(m.r50, 0.5), "{}", m.r50);
    }

    /// With several answers, R@k is the share found within k, MRR is at the
    /// first one found, and nDCG@10 is 1 for the best ranking they allow.
    #[test]
    fn metrics_share_several_answers() {
        let mut m = Metrics::default();
        m.add(&[Some(2), Some(7), None, Some(30)]);
        let m = m.finish();
        assert!(close(m.r1, 0.0));
        assert!(close(m.r5, 0.25));
        assert!(close(m.r10, 0.5));
        assert!(close(m.r50, 0.75));
        assert!(close(m.mrr, 0.5));
        let dcg = 1.0 / 3f64.log2() + 1.0 / 8f64.log2();
        let ideal: f64 = (1..=4).map(|i| 1.0 / (i as f64 + 1.0).log2()).sum();
        assert!(close(m.ndcg10, dcg / ideal), "{}", m.ndcg10);
        let mut best = Metrics::default();
        best.add(&[Some(2), Some(1)]);
        assert!(close(best.finish().ndcg10, 1.0));
    }

    fn hit(name: &str, sibling: Option<&str>) -> Hit {
        Hit {
            name: name.into(),
            kind: "theorem".into(),
            library: "Mathlib".into(),
            module: "M".into(),
            signature: String::new(),
            value: None,
            title: None,
            summary: None,
            description_source: None,
            flags: Flags {
                additive_sibling: sibling.map(String::from),
                ..Default::default()
            },
            score: 0.0,
            source_url: None,
            text: String::new(),
            snapshot_ids: Vec::new(),
            status: None,
            verified: None,
        }
    }

    /// An excluded hit doesn't take a rank, and a hit counts for the
    /// `to_additive` counterpart folded into it.
    #[test]
    fn ranks_skip_excluded_hits_and_count_folded_counterparts() {
        let hits = [
            hit("self_thm", None),
            hit("mul_comm", Some("add_comm")),
            hit("other", None),
            hit("wanted", None),
        ];
        let answers = ["wanted".to_string(), "add_comm".into(), "absent".into()];
        let exclude = ["self_thm".to_string()];
        assert_eq!(ranks(&answers, &hits, &exclude), [Some(3), Some(1), None]);
    }

    #[test]
    fn answers_follow_deprecations_and_drop_what_is_missing() {
        let resolution = |name: &str, exists: bool, to: Option<&str>| Resolution {
            name: name.into(),
            exists,
            deprecated_to: to.map(String::from),
            imports: None,
            suggestions: Vec::new(),
        };
        let found: HashMap<String, Resolution> = [
            resolution("old", true, Some("new")),
            resolution("same", true, None),
            resolution("gone", false, None),
        ]
        .into_iter()
        .map(|r| (r.name.clone(), r))
        .collect();
        let answers = [
            "old".to_string(),
            "same".into(),
            "gone".into(),
            "unasked".into(),
        ];
        assert_eq!(
            map_answers(&answers, &found),
            [Some("new".to_string()), Some("same".into()), None, None]
        );
    }

    /// Every style of a target lands on one side, the same on every run.
    #[test]
    fn mathlib_qr_becomes_a_set_split_by_target() {
        let items: Vec<QrItem> = serde_json::from_value(serde_json::json!([
            {"full_name": "Nat.add_comm", "id": 1, "q1a_lean": "a + b = b + a",
             "q2_slogan": "addition commutes", "q3_nickname": ""},
            {"full_name": "Nat.mul_comm", "q1c_natural": "multiplication commutes"},
        ]))
        .unwrap();
        let set = from_mathlib_qr(items);
        assert_eq!(set.name, "MathlibQR");
        let styles: Vec<(&str, &str)> = (set.items.iter())
            .map(|i| (i.style.as_str(), i.query.text.as_deref().unwrap()))
            .collect();
        assert_eq!(
            styles,
            [
                ("q1a_lean", "a + b = b + a"),
                ("q2_slogan", "addition commutes"),
                ("q1c_natural", "multiplication commutes"),
            ]
        );
        assert_eq!(set.items[0].answers, ["Nat.add_comm"]);
        assert_eq!(set.items[0].split, set.items[1].split);
        assert_eq!(set.items[0].split, split_of("Nat.add_comm"));
        assert_eq!(split_of("Nat.add_comm"), split_of("Nat.add_comm"));
        // Both halves get items.
        let dev = (0..200)
            .filter(|i| split_of(&format!("t{i}")) == Split::Dev)
            .count();
        assert!((60..140).contains(&dev), "{dev}");
    }

    #[test]
    fn a_set_written_reads_back() {
        let set = Set {
            name: "s".into(),
            about: "a \"quoted\" note".into(),
            items: vec![
                Item {
                    id: "x".into(),
                    style: "nl".into(),
                    split: Split::Dev,
                    query: Query {
                        text: Some("q".into()),
                        ..Default::default()
                    },
                    answers: vec!["A".into()],
                    exclude: Vec::new(),
                    source: None,
                };
                2
            ],
        };
        let text = write_set(&set).unwrap();
        assert_eq!(text.lines().count(), 6, "{text}");
        // The default limit isn't written: a run asks for its own.
        assert!(!text.contains("limit"), "{text}");
        let back: Set = serde_json::from_str(&text).unwrap();
        assert_eq!(back.about, set.about);
        assert_eq!(back.items.len(), 2);
        assert_eq!(back.items[1].answers, ["A"]);
    }

    /// A description written for a query replaces the dense lane's text,
    /// comes before it, or goes in the query's `description` field.
    #[test]
    fn a_written_description_is_used_as_asked() {
        let q = Query {
            latex: Some("a^2 + b^2 = c^2".into()),
            ..Default::default()
        };
        let d = "The Pythagorean theorem.";
        let (sent, dense) = described(&q, d, Describe::Dense);
        assert_eq!((sent.latex, sent.description), (q.latex.clone(), None));
        assert_eq!(dense.as_deref(), Some(d));
        let (_, dense) = described(&q, d, Describe::DenseAndQuery);
        assert_eq!(
            dense.as_deref(),
            Some("The Pythagorean theorem.\na^2 + b^2 = c^2")
        );
        let (sent, dense) = described(&q, d, Describe::Field);
        assert_eq!(sent.description.as_deref(), Some(d));
        assert_eq!(sent.latex, q.latex);
        assert_eq!(dense, None);
    }

    /// The engine's query describer, not the set, describes a query under
    /// `+described`: it is sent as it is.
    #[test]
    fn a_served_description_leaves_the_query_to_the_engine() {
        let q = Query {
            latex: Some("a^2 + b^2 = c^2".into()),
            ..Default::default()
        };
        let (sent, dense) = described(&q, "unused", Describe::Served);
        assert_eq!((sent.latex, sent.description, dense), (q.latex, None, None));
        assert_eq!(Describe::Served.suffix(), "+described");
    }

    /// A query's record ranks its answers past excluded hits and keeps the
    /// hits as returned, folded counterparts included.
    #[test]
    fn a_record_keeps_ranks_and_hits() {
        let item = Item {
            id: "add_comm#q".into(),
            style: "q".into(),
            split: Split::Dev,
            query: Query::default(),
            answers: vec!["add_comm".into()],
            exclude: vec!["self_thm".into()],
            source: None,
        };
        let hits = [hit("self_thm", None), hit("mul_comm", Some("add_comm"))];
        let r = record("S", "fused", &item, &item.answers, &hits);
        assert_eq!(r.ranks, [Some(1)]);
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(
            v,
            serde_json::json!({
                "set": "S", "config": "fused", "id": "add_comm#q", "style": "q",
                "split": "dev", "answers": ["add_comm"], "exclude": ["self_thm"],
                "ranks": [1],
                "hits": [
                    {"name": "self_thm", "sibling": null, "score": 0.0},
                    {"name": "mul_comm", "sibling": "add_comm", "score": 0.0},
                ],
            })
        );
    }

    #[test]
    fn a_set_reads_with_its_optional_fields() {
        let set: Set = serde_json::from_value(serde_json::json!({
            "name": "physics-papers",
            "items": [
                {"id": "doc-6", "style": "doc/latex", "split": "test",
                 "query": {"latex": "\\operatorname{var}(A)"},
                 "answers": [], "source": "https://www.alphaxiv.org/abs/2310.05039"},
                {"id": "p-1", "style": "QuantumInfo", "split": "dev",
                 "query": {"goal": "⊢ x = x"}, "answers": ["a"], "exclude": ["p"]}
            ]
        }))
        .unwrap();
        assert_eq!(set.items[0].split, Split::Test);
        assert!(set.items[0].answers.is_empty());
        assert_eq!(set.items[1].exclude, ["p"]);
        assert_eq!(set.items[1].query.goal.as_deref(), Some("⊢ x = x"));
    }
}
