# Changelog

pisa follows [semantic versioning](https://semver.org). Each release lists
what changed for those who run pisa and for those who call it.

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
