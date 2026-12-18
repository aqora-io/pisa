# Changelog

pisa follows [semantic versioning](https://semver.org). Each release lists
what changed for those who run pisa and for those who call it.

## [1.2.0]

References in search.

- **References.** Search finds what pisa hasn't compiled, such as a
  registry's entries, beside its declarations: see
  [References](docs/search.md#references).
  - `PUT /references/{library}` keeps up to 64, each with an `id`, a `rev`
    and a `title`; `GET /references/{library}` lists what is kept; and
    `DELETE /references/{library}/{id}` forgets one. A `PUT` or a `DELETE`
    within a scope is a 403 `forbidden`, so a gateway that always sends a
    scope lets no caller change them.
  - A query finds them with `references: true`, as hits of kind
    `reference`, and alone with `kinds: ["reference"]` too. Without
    `references: true`, no query returns one.
  - The database keeps them, with their vectors, in a new table,
    `search_references`. Every server brings its collection in step with
    it as its index opens and every 6 hours, so a new version's collection
    has them without embedding them again.
  - The Rust and Python clients have `put_references`, `list_references`
    and `delete_reference`, and TypeScript `putReferences`,
    `listReferences` and `deleteReference`. Python's `search` takes
    `references=True`.
- **Behaviour changes.**
  - pisa itself now answers `forbidden` for a scope's change to references,
    as it does for a scope without an editable group that would queue a
    job.
  - Rust's `Query` has a new field, `references`: a struct literal without
    `..Default::default()` needs it.
- **Upgrading.**
  - Upgrade the servers before anything pushes references or asks for
    them: a 1.1.0 server answers `/references/…` with a 404, and ignores a
    query's `references`.
  - A 1.1.0 server that reads a collection with references, during a
    rollout or after a rollback, returns none of them, but takes a
    reference's `id` for a declaration's name where a query names one.
    Delete the references before running 1.1.0 on that collection for
    long.

## [1.1.0]

Scopes of several groups.

- **Scopes of several groups.** `Pisa-Scope: user=a; readonly public=true`:
  groups separated by `;`, each editable or `readonly`. A request reaches
  what any group matches, and a read-only group reaches snapshots only. The
  first editable group is the home, which stamps what a request creates and
  keys run names and idempotency keys. A scope of one group behaves as in
  1.0.0.
  - `PATCH /snapshots/{id}` can set a key of a read-only group, which is
    how a snapshot is published.
  - A scope without an editable group creates nothing: a request that would
    queue a job is a 403 `forbidden`, and `POST /check/batch` reports
    `forbidden` in each item's `error`.
  - The Rust client has `Client::with_scope_groups` and re-exports `Scope`.
    Python's `scope=` and TypeScript's `scope` take a map or the header text.
- **Behaviour changes.**
  - A scope's value can no longer contain `;`, which now separates groups.
    TypeScript's client throws for a `;` or `,` in a value, and for a key
    that is empty or holds a `;`, `,` or `=`.
  - Within a scope, a snapshot shows its idempotency key only to the scope
    that made it. One made without a scope no longer shows its key to a
    scope.
- **Upgrading.**
  - Upgrade servers and workers before any client or gateway sends a scope
    of several groups.
  - In 1.0.0 a `;` in a scope's value was inert, and every client accepted
    it. Anything that builds a scope from values it doesn't control, such
    as a gateway's `user=<the token's subject>`, must refuse a `;` in them,
    or give them as a map to a 1.1.0 client, which refuses it, before or
    with the server's upgrade: 1.1.0 reads `user=x; user=victim` as two
    editable groups, the second another tenant's.
  - A job queued by 1.0.0 whose scope has a `;` in a value no longer loads
    after the upgrade, and what such a scope labelled, with the `;` in the
    label's value, no scope matches any more.

## [1.0.0]

The first public release.

- **Starting fresh.** Databases and stores made by builds before 1.0 aren't
  supported. Start 1.0 with an empty database and store: the schema is one
  migration, and no compatibility code remains.
- **Server and workers.**
  - Checks, batches, proof sessions, documents on Lean Beam, snapshots,
    runs, audits, acceptance with `lake comparator`, rebuilds, settles,
    amendments and refutations.
  - Jobs, with async requests on every long endpoint. Cancelling one
    withdraws it if it is queued, and stops a running check, session
    check, snapshot verify or acceptance.
  - Scopes.
  - Environments with a pool each.
  - Declaration search over Qdrant, snapshots included.
  - Describing formal queries, optional: with
    `PISA_SEARCH_QUERY_DESCRIBE_MODEL` (the chart's
    `search.queryDescribeModel`), a Claude or OpenAI model describes a query
    written in LaTeX or Lean in plain English before it is embedded, and
    `/health`'s `search.query_describe_model` names the model. A describe
    model with an empty key is a startup error, as with an unset one.
  - `pisa-search eval` writes each query's ranks and hits (`--per-query`),
    asks for up to the fusion's 100 hits (`--limit`), and evaluates
    descriptions of queries, written apart (`--describe`) or by a model
    (`--query-describe-model`).
- **Packages.**
  - Crates `pisa-protocol` and `pisa-client`.
  - PyPI `pisa-client`.
  - The Rust and Python clients send headers of their own with every
    request, such as a gateway's bearer token: `Client::with_header`, and
    `Client(url, headers={...})`.
  - The error kinds `unauthorized` (401) and `forbidden` (403), which a
    gateway in front of pisa answers and pisa itself never does: Python's
    `UnauthorizedError` and `ForbiddenError`. Rust's `ErrorKind` is
    `#[non_exhaustive]`, so later kinds come in minor releases.
  - npm `@aqora/pisa-client` and `@aqora/pisa-react`.
  - The Helm chart, at `oci://ghcr.io/aqora-io/charts/pisa`.
  - The images `ghcr.io/aqora-io/pisa-server` and
    `ghcr.io/aqora-io/pisa-worker`. A worker image is tagged
    `<release>-<environment version>`: `1.0.0-v4.36.0-ca45ccf8` has Lean
    v4.36.0 alone, and `1.0.0-v4.36.0-54500a67` has Mathlib, Physlib and
    CSLib too.
- **Changes from the builds before 1.0**, for those who ran one:
  - `PISA_SEARCH_TEI` is now `PISA_SEARCH_EMBEDDER`.
  - `PISA_SEARCH_NO_SNAPSHOTS` is replaced by `PISA_SEARCH_SNAPSHOTS`.
  - `PISA_SEARCH_ENV_ID` and `--env-id` are now `PISA_SEARCH_VERSION` and
    `--version`.
  - The chart's `search.envId` is now `search.version`.
  - `GET /snapshots/accept` takes `?against=`.
  - `POST /snapshots/{id}/verify` takes its `timeout` and `again` as a
    JSON body.
  - `DELETE /sessions/{id}` is new.
  - An acceptance's pairs no longer have `challenge_module` and
    `solution_module`, and the pair error kind `build_failed` is gone.
  - A worker's lease defaults to 30 s.
  - The chart's images come from ghcr.io.
