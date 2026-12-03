//! The scope a request runs in (see [`Scope`]): what it creates is stamped
//! with the scope's labels, and what it reads keeps to them. A server runs
//! each request within its scope, and a worker each job. Work of their own,
//! such as sweeps and the search index, runs in none and sees everything.

use std::collections::BTreeMap;
use std::future::Future;

pub use pisa_protocol::scope::Scope;

tokio::task_local! {
    static SCOPE: Scope;
    /// Set within [`reading`].
    static READING: ();
}

/// Runs `f` within `scope`.
pub async fn within<F: Future>(scope: Scope, f: F) -> F::Output {
    SCOPE.scope(scope, f).await
}

/// Runs `f` as a read: within it, entries are reached through every group
/// of the scope. Outside it, through the editable groups only.
pub async fn reading<F: Future>(f: F) -> F::Output {
    READING.scope((), f).await
}

/// The scope the current task runs in: none outside [`within`].
pub fn current() -> Scope {
    SCOPE.try_with(Clone::clone).unwrap_or_default()
}

/// Whether the current task runs within [`reading`].
fn is_reading() -> bool {
    READING.try_with(|()| ()).is_ok()
}

/// Whether an entry with `labels` is there for the current task: any group
/// of its scope reaches it within [`reading`], and an editable one outside.
pub(crate) fn reaches(labels: &BTreeMap<String, String>) -> bool {
    let scope = current();
    if is_reading() {
        scope.reads(labels)
    } else {
        scope.edits(labels)
    }
}

/// The labels of each group that reaches entries now: every group within
/// [`reading`], else the editable ones. `None` without a scope.
pub(crate) fn groups() -> Option<Vec<BTreeMap<String, String>>> {
    let scope = current();
    if scope.is_empty() {
        return None;
    }
    let reading = is_reading();
    let reached = scope.groups().iter().filter(|g| reading || !g.readonly());
    Some(reached.map(|g| g.labels().clone()).collect())
}

/// Whether the labels `text` (JSON) gives are in the current scope's
/// editable groups, within [`reading`] too: what isn't an entry is never
/// read through a read-only group.
pub(crate) fn in_scope(text: &str) -> bool {
    let scope = current();
    scope.is_empty()
        || serde_json::from_str::<BTreeMap<String, String>>(text).is_ok_and(|l| scope.edits(&l))
}

/// The current scope's home labels, as JSON text, for what a request creates.
pub(crate) fn stamp() -> String {
    serde_json::to_string(current().home().unwrap_or(&BTreeMap::new())).unwrap_or_default()
}
