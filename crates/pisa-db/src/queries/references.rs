// The queries for `References` (see `crate::references`).
// Included by `backend.rs` once per backend.

use diesel::{ExpressionMethods, QueryDsl};
use diesel_async::RunQueryDsl;
use serde_json::Value;

use crate::catalog::Fail;
use crate::db::{DbError, retry};
use crate::references::Kept;
use crate::schema::search_references;

/// Ids per `IN (…)`, well under either backend's parameter limit.
const REFERENCE_CHUNK: usize = 500;

pub(crate) async fn put_references(
    db: &Handle,
    library: &str,
    references: &[Kept],
) -> Result<(), DbError> {
    // All or none: whoever pushed them takes a failure to have kept none.
    retry(|| async {
        let mut c = conn(db).await?;
        let conn = &mut *c;
        tx!(conn, {
            for r in references {
                diesel::insert_into(search_references::table)
                    .values((
                        search_references::library.eq(library),
                        search_references::id.eq(&r.id),
                        search_references::rev.eq(&r.rev),
                        search_references::record.eq(&r.record),
                    ))
                    .on_conflict((search_references::library, search_references::id))
                    .do_update()
                    .set((
                        search_references::rev.eq(&r.rev),
                        search_references::record.eq(&r.record),
                    ))
                    .execute(conn)
                    .await?;
            }
            Ok(())
        })
        .map_err(db_error)
    })
    .await
}

pub(crate) async fn amend_references(
    db: &Handle,
    library: &str,
    references: &[Kept],
) -> Result<Vec<bool>, DbError> {
    retry(|| async {
        let mut c = conn(db).await?;
        let mut amended = Vec::with_capacity(references.len());
        for r in references {
            let n = diesel::update(
                search_references::table
                    .filter(search_references::library.eq(library))
                    .filter(search_references::id.eq(&r.id))
                    .filter(search_references::rev.eq(&r.rev)),
            )
            .set(search_references::record.eq(&r.record))
            .execute(&mut *c)
            .await?;
            amended.push(n == 1);
        }
        Ok(amended)
    })
    .await
}

pub(crate) async fn delete_reference(db: &Handle, library: &str, id: &str) -> Result<(), DbError> {
    retry(|| async {
        diesel::delete(
            search_references::table
                .filter(search_references::library.eq(library))
                .filter(search_references::id.eq(id)),
        )
        .execute(&mut *conn(db).await?)
        .await?;
        Ok(())
    })
    .await
}

pub(crate) async fn delete_reference_at(
    db: &Handle,
    library: &str,
    id: &str,
    rev: &str,
) -> Result<(), DbError> {
    retry(|| async {
        diesel::delete(
            search_references::table
                .filter(search_references::library.eq(library))
                .filter(search_references::id.eq(id))
                .filter(search_references::rev.eq(rev)),
        )
        .execute(&mut *conn(db).await?)
        .await?;
        Ok(())
    })
    .await
}

pub(crate) async fn reference_revs(
    db: &Handle,
    library: &str,
) -> Result<Vec<(String, String)>, DbError> {
    Ok(search_references::table
        .filter(search_references::library.eq(library))
        .order(search_references::id)
        .select((search_references::id, search_references::rev))
        .load(&mut *conn(db).await?)
        .await?)
}

pub(crate) async fn all_reference_revs(
    db: &Handle,
) -> Result<Vec<(String, String, String)>, DbError> {
    Ok(search_references::table
        .order((search_references::library, search_references::id))
        .select((
            search_references::library,
            search_references::id,
            search_references::rev,
        ))
        .load(&mut *conn(db).await?)
        .await?)
}

pub(crate) async fn references(
    db: &Handle,
    library: &str,
    ids: &[String],
) -> Result<Vec<(String, String, Value)>, DbError> {
    let mut c = conn(db).await?;
    let mut found = Vec::new();
    for chunk in ids.chunks(REFERENCE_CHUNK) {
        let rows: Vec<(String, String, Value)> = search_references::table
            .filter(search_references::library.eq(library))
            .filter(search_references::id.eq_any(chunk))
            .order(search_references::id)
            .select((
                search_references::id,
                search_references::rev,
                search_references::record,
            ))
            .load(&mut *c)
            .await?;
        found.extend(rows);
    }
    Ok(found)
}
