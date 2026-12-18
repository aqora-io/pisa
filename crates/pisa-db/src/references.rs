//! References: what search finds that pisa hasn't compiled, such as a
//! registry's entries, as whoever keeps them pushed them. Each is of a
//! library, with a revision that tells one state of it from another, and
//! the search service's record of it: its text and its vector.

use serde_json::Value;

use crate::backend::dispatch;
use crate::db::{Db, DbError};

/// A reference as kept: its id in its library, its revision, and the search
/// service's record of it.
#[derive(Debug, Clone, PartialEq)]
pub struct Kept {
    pub id: String,
    pub rev: String,
    pub record: Value,
}

#[derive(Clone)]
pub struct References {
    db: Db,
}

impl References {
    pub fn new(db: Db) -> References {
        References { db }
    }

    /// Keeps `references` of `library`, each in place of the one of its id.
    pub async fn put(&self, library: &str, references: &[Kept]) -> Result<(), DbError> {
        dispatch!(&self.db, put_references(library, references))
    }

    /// Keeps the record of each of `references` that `library` still has at
    /// its revision, and says of each whether it did.
    pub async fn amend(&self, library: &str, references: &[Kept]) -> Result<Vec<bool>, DbError> {
        dispatch!(&self.db, amend_references(library, references))
    }

    /// Forgets `library`'s reference `id`, if it has one.
    pub async fn delete(&self, library: &str, id: &str) -> Result<(), DbError> {
        dispatch!(&self.db, delete_reference(library, id))
    }

    /// Forgets `library`'s reference `id`, if it has it at `rev`.
    pub async fn delete_at(&self, library: &str, id: &str, rev: &str) -> Result<(), DbError> {
        dispatch!(&self.db, delete_reference_at(library, id, rev))
    }

    /// The revision of each of `library`'s references, by id, in order.
    pub async fn revs(&self, library: &str) -> Result<Vec<(String, String)>, DbError> {
        dispatch!(&self.db, reference_revs(library))
    }

    /// Every reference's library, id and revision.
    pub async fn all_revs(&self) -> Result<Vec<(String, String, String)>, DbError> {
        dispatch!(&self.db, all_reference_revs())
    }

    /// Those of `ids` that `library` has.
    pub async fn get(&self, library: &str, ids: &[String]) -> Result<Vec<Kept>, DbError> {
        let rows = dispatch!(&self.db, references(library, ids))?;
        Ok(rows
            .into_iter()
            .map(|(id, rev, record)| Kept { id, rev, record })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// In-memory SQLite, and the PostgreSQL at `PISA_TEST_DATABASE_URL` if
    /// that is set; with a library of the test's own, as tests share it.
    async fn references() -> Vec<(References, String)> {
        let mut dbs = vec![Db::memory().await];
        if let Ok(url) = std::env::var("PISA_TEST_DATABASE_URL") {
            dbs.push(Db::connect(Some(&url)).await.unwrap());
        }
        dbs.into_iter()
            .map(|db| {
                let library = format!("palomar-{}", uuid::Uuid::new_v4().simple());
                (References::new(db), library)
            })
            .collect()
    }

    fn kept(id: &str, rev: &str, title: &str) -> Kept {
        Kept {
            id: id.into(),
            rev: rev.into(),
            record: json!({"title": title}),
        }
    }

    #[tokio::test]
    async fn a_reference_is_kept_in_place_of_the_one_of_its_id() {
        for (r, library) in references().await {
            assert!(r.revs(&library).await.unwrap().is_empty());
            r.put(&library, &[kept("b", "1", "B"), kept("a", "1", "A")])
                .await
                .unwrap();
            r.put(&library, &[kept("a", "2", "A again")]).await.unwrap();
            assert_eq!(
                r.revs(&library).await.unwrap(),
                [("a".to_string(), "2".to_string()), ("b".into(), "1".into())]
            );
            let ids = ["a".to_string(), "c".to_string()];
            assert_eq!(
                r.get(&library, &ids).await.unwrap(),
                [kept("a", "2", "A again")]
            );
        }
    }

    #[tokio::test]
    async fn a_reference_is_its_librarys() {
        for (r, library) in references().await {
            let other = format!("{library}-other");
            r.put(&library, &[kept("a", "1", "A")]).await.unwrap();
            r.put(&other, &[kept("a", "7", "Another A")]).await.unwrap();
            assert_eq!(
                r.revs(&library).await.unwrap(),
                [("a".to_string(), "1".to_string())]
            );
            let mine: Vec<(String, String, String)> = (r.all_revs().await.unwrap().into_iter())
                .filter(|(l, _, _)| l.starts_with(&library))
                .collect();
            assert_eq!(
                mine,
                [
                    (library.clone(), "a".to_string(), "1".to_string()),
                    (other.clone(), "a".into(), "7".into())
                ]
            );

            // One at another revision stays.
            r.delete_at(&library, "a", "2").await.unwrap();
            assert_eq!(r.revs(&library).await.unwrap().len(), 1);
            r.delete(&library, "a").await.unwrap();
            // Forgetting one that isn't there is nothing.
            r.delete(&library, "a").await.unwrap();
            assert!(r.revs(&library).await.unwrap().is_empty());
            r.delete_at(&other, "a", "7").await.unwrap();
            assert!(r.revs(&other).await.unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn a_batch_that_fails_keeps_none_of_it() {
        for (r, library) in references().await {
            // PostgreSQL refuses a NUL in text, which SQLite keeps.
            let batch = [kept("a", "1", "A"), kept("b\0", "1", "B")];
            if r.put(&library, &batch).await.is_err() {
                assert!(r.revs(&library).await.unwrap().is_empty());
            }
        }
    }

    #[tokio::test]
    async fn a_record_is_amended_only_at_its_revision() {
        for (r, library) in references().await {
            r.put(&library, &[kept("a", "2", "A"), kept("b", "1", "B")])
                .await
                .unwrap();
            r.delete(&library, "b").await.unwrap();
            let amended = [
                kept("a", "1", "An older A"),
                kept("b", "1", "B again"),
                kept("a", "2", "A again"),
            ];
            assert_eq!(
                r.amend(&library, &amended).await.unwrap(),
                [false, false, true]
            );
            let ids = ["a".to_string(), "b".to_string()];
            assert_eq!(
                r.get(&library, &ids).await.unwrap(),
                [kept("a", "2", "A again")]
            );
        }
    }
}
