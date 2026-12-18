//! References: what search finds that pisa hasn't compiled, such as a
//! registry's entries. Whoever keeps them pushes them. The database keeps
//! each as it was pushed, with its vector, and the declarations collection
//! has a point for each.
//!
//! The database is what there is. Every replica brings its collection in
//! step with it when its engine opens and every few hours: that fills a new
//! version's collection, with the vectors kept, and repairs a write that
//! failed halfway.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use pisa_db::references::{Kept, References};
use pisa_protocol::search::{Reference, ReferenceRev};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::dense::{Embedder, quantize, reference_view};
use crate::engine::Engine;
use crate::indexer::{
    EMBED_BATCH, RECONCILE_EVERY, RETRY_AFTER, UPSERT_BATCH, decode_vector, encode_vector,
};
use crate::points::{self, REFERENCE};
use crate::qdrant::is;

/// What the database keeps of a reference.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub reference: Reference,
    /// The embedding model `vector` is from: one of another model than the
    /// collection's is made again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Quantized like the bundle's vectors, in hex.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vector: Option<String>,
}

fn store(engine: &Engine) -> anyhow::Result<&References> {
    (engine.references.as_ref()).ok_or_else(|| anyhow::anyhow!("this server keeps no references"))
}

/// The model of the collection's vectors and what embeds with it, if
/// references get vectors.
fn embedding(engine: &Engine) -> Option<(&str, &Embedder)> {
    let model = engine.manifest.embedding_model.as_deref()?;
    Some((model, engine.embedder.as_ref()?))
}

/// The vector of each of `references`, as a record keeps it.
async fn embed(embedder: &Embedder, references: &[&Reference]) -> anyhow::Result<Vec<String>> {
    let mut vectors = Vec::with_capacity(references.len());
    for chunk in references.chunks(EMBED_BATCH) {
        let texts: Vec<String> = chunk.iter().map(|r| reference_view(r)).collect();
        let embedder = embedder.clone();
        let embedded = tokio::task::spawn_blocking(move || embedder.embed(&texts)).await??;
        vectors.extend(embedded.iter().map(|v| encode_vector(&quantize(v))));
    }
    Ok(vectors)
}

fn kept(record: &Record) -> Kept {
    Kept {
        id: record.reference.id.clone(),
        rev: record.reference.rev.clone(),
        record: json!(record),
    }
}

/// `record`'s vector, if it is of `model` and can be read.
fn vector(record: &Record, model: &str) -> Option<Vec<f32>> {
    let kept = (record.vector.as_deref()).filter(|_| record.model.as_deref() == Some(model));
    kept.and_then(decode_vector)
}

/// `record`'s point in `engine`'s collection, with its vector if that is of
/// the collection's model.
fn point(engine: &Engine, library: &str, record: &Record) -> Value {
    let dense = (engine.manifest.embedding_model.as_deref())
        .and_then(|model| Some((model, vector(record, model)?)));
    let dense = dense.as_ref().map(|(model, vector)| (*model, &vector[..]));
    let stats = &engine.manifest.field_stats;
    points::reference_point(library, &record.reference, dense, stats)
}

/// Keeps `references` of `library`, each in place of the one of its id, and
/// indexes them.
pub async fn put(engine: &Engine, library: &str, references: Vec<Reference>) -> anyhow::Result<()> {
    let store = store(engine)?;
    let embedded = match embedding(engine) {
        Some((model, embedder)) => {
            let references: Vec<&Reference> = references.iter().collect();
            Some((model, embed(embedder, &references).await?))
        }
        None => None,
    };
    let records: Vec<Record> = references
        .into_iter()
        .enumerate()
        .map(|(i, reference)| Record {
            reference,
            model: embedded.as_ref().map(|(model, _)| model.to_string()),
            vector: embedded.as_ref().map(|(_, vectors)| vectors[i].clone()),
        })
        .collect();
    let rows: Vec<Kept> = records.iter().map(kept).collect();
    store.put(library, &rows).await?;
    let points = records.iter().map(|r| point(engine, library, r)).collect();
    if let Err(e) = engine.q.upsert(&engine.collection, points).await {
        // To whoever pushes, kept means indexed: these are to push again.
        // One pushed again meanwhile is that push's, and stays. One that
        // can't be forgotten is indexed when the collection is next brought
        // in step.
        for row in &rows {
            let _ = store.delete_at(library, &row.id, &row.rev).await;
        }
        return Err(e);
    }
    Ok(())
}

/// Forgets `library`'s reference `id`, and its point.
pub async fn delete(engine: &Engine, library: &str, id: &str) -> anyhow::Result<()> {
    store(engine)?.delete(library, id).await?;
    let point = points::reference_id(library, id);
    engine.q.delete_ids(&engine.collection, &[point]).await
}

/// The references kept for `library`, by id.
pub async fn list(engine: &Engine, library: &str) -> anyhow::Result<Vec<ReferenceRev>> {
    let revs = store(engine)?.revs(library).await?;
    Ok(revs
        .into_iter()
        .map(|(id, rev)| ReferenceRev { id, rev })
        .collect())
}

/// Brings `engine`'s collection in step with the database: writes the point
/// of each reference it lacks, has in another state, or has without a vector
/// of the collection's model that this server can make, with the vector kept
/// if that is of the collection's model and one made now, and kept, if not;
/// and deletes the points of references that are gone.
pub async fn reconcile(engine: &Engine) -> anyhow::Result<()> {
    let store = store(engine)?;
    let (q, c) = (&engine.q, &engine.collection);
    // What Qdrant has, read before what is kept: a reference is kept before
    // it is indexed, so a point read here without a row is of one deleted.
    // Each point's revision, and its vector's model if it has one.
    let mut have: HashMap<String, (String, Option<String>)> = HashMap::new();
    let mut offset = None;
    loop {
        let filter = json!({"must": [is("source", REFERENCE)]});
        let payload = json!(["rev", "model"]);
        let (page, next) = q.scroll(c, filter, payload, 10_000, offset).await?;
        for p in page {
            let field = |name: &str| Some(p.payload.as_ref()?.get(name)?.as_str()?.to_string());
            have.insert(p.id(), (field("rev").unwrap_or_default(), field("model")));
        }
        match next {
            Some(next) => offset = Some(next),
            None => break,
        }
    }
    let model = embedding(engine).map(|(model, _)| model);
    let mut stale: HashMap<String, Vec<String>> = HashMap::new();
    for (library, id, rev) in store.all_revs().await? {
        let in_step = (have.remove(&points::reference_id(&library, &id)))
            .is_some_and(|(at, of)| at == rev && (model.is_none() || of.as_deref() == model));
        if !in_step {
            stale.entry(library).or_default().push(id);
        }
    }
    // What is left has no row. It goes first: writing the others can fail,
    // on an embedder that is down.
    let gone: Vec<String> = have.into_keys().collect();
    q.delete_ids(c, &gone).await?;
    let written: usize = stale.values().map(Vec::len).sum();
    for (library, ids) in stale {
        for ids in ids.chunks(UPSERT_BATCH) {
            let mut records: Vec<Record> = (store.get(&library, ids).await?.into_iter())
                .filter_map(|k| serde_json::from_value(k.record).ok())
                .collect();
            if let Some((model, embedder)) = embedding(engine) {
                let other: Vec<usize> = (0..records.len())
                    .filter(|&i| vector(&records[i], model).is_none())
                    .collect();
                let references: Vec<&Reference> =
                    other.iter().map(|&i| &records[i].reference).collect();
                let vectors = embed(embedder, &references).await?;
                for (&i, vector) in other.iter().zip(vectors) {
                    records[i].model = Some(model.to_string());
                    records[i].vector = Some(vector);
                }
                let rows: Vec<Kept> = other.iter().map(|&i| kept(&records[i])).collect();
                // One pushed again or deleted while it was embedded stays as
                // it is now: whoever changed it indexed it.
                let amended = store.amend(&library, &rows).await?;
                let changed: HashSet<&str> = (rows.iter().zip(amended))
                    .filter_map(|(row, amended)| (!amended).then_some(row.id.as_str()))
                    .collect();
                records.retain(|r| !changed.contains(r.reference.id.as_str()));
            }
            let points = records.iter().map(|r| point(engine, &library, r)).collect();
            q.upsert(c, points).await?;
        }
    }
    if written > 0 || !gone.is_empty() {
        tracing::info!(written, deleted = gone.len(), "references brought in step");
    }
    Ok(())
}

/// Keeps `engine`'s collection in step with the database's references: now,
/// and every few hours.
pub async fn keep_in_step(engine: Arc<Engine>) {
    loop {
        let wait = match reconcile(&engine).await {
            Ok(()) => RECONCILE_EVERY,
            Err(e) => {
                tracing::warn!("bringing references in step failed: {e:#}");
                RETRY_AFTER
            }
        };
        tokio::time::sleep(wait).await;
    }
}
