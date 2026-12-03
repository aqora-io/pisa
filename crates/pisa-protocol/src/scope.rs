//! A request's scope: labels that bound what the request creates and what it
//! reads. A request sends them as the header
//! `Pisa-Scope: user=42,org=7; readonly public=true`: one or more groups
//! separated by `;`, of which a request may match any (or), each a list of
//! `key=value` pairs that must all match (and). A group is editable, or
//! read-only if it starts with `readonly`: what it reaches can be read but
//! not changed. The first editable group is the home: the server stamps its
//! labels on what the request creates, and keys run names and idempotency
//! keys by them. An empty scope, a request without the header, bounds
//! nothing.

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::labels::{MAX_LABELS, check_label_key};

/// The header a request sends its scope in.
pub const HEADER: &str = "pisa-scope";

/// The most groups a scope has.
pub const MAX_GROUPS: usize = 8;

/// The longest value of a scope's label, in bytes, as for any label.
const MAX_VALUE: usize = 512;

/// One group of a scope: labels that must all match, and whether what it
/// reaches is read-only.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Group {
    labels: BTreeMap<String, String>,
    readonly: bool,
}

impl Group {
    pub fn labels(&self) -> &BTreeMap<String, String> {
        &self.labels
    }

    pub fn readonly(&self) -> bool {
        self.readonly
    }

    fn matches(&self, labels: &BTreeMap<String, String>) -> bool {
        self.labels.iter().all(|(k, v)| labels.get(k) == Some(v))
    }

    fn header(&self) -> String {
        let pairs: Vec<String> = self
            .labels
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        let pairs = pairs.join(",");
        if self.readonly {
            format!("readonly {pairs}")
        } else {
            pairs
        }
    }
}

/// A request's scope: groups of labels, any of which may match.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct Scope(Vec<Group>);

impl Scope {
    /// The scope of one editable group of `labels`, checked as the header's
    /// are. No labels is no scope.
    pub fn new(labels: BTreeMap<String, String>) -> Result<Scope, String> {
        if labels.is_empty() {
            return Ok(Scope::default());
        }
        Scope::default().or(labels)
    }

    /// The scope with an editable group of `labels` added.
    pub fn or(self, labels: BTreeMap<String, String>) -> Result<Scope, String> {
        self.with(labels, false)
    }

    /// The scope with a read-only group of `labels` added.
    pub fn or_readonly(self, labels: BTreeMap<String, String>) -> Result<Scope, String> {
        self.with(labels, true)
    }

    fn with(mut self, labels: BTreeMap<String, String>, readonly: bool) -> Result<Scope, String> {
        if labels.is_empty() {
            return Err("a scope's group needs at least one label".to_string());
        }
        if labels.len() > MAX_LABELS {
            return Err(format!(
                "a scope's group has {} labels; it can have at most {MAX_LABELS}",
                labels.len()
            ));
        }
        for (key, value) in &labels {
            check_label_key(key)?;
            if value.is_empty() || value.len() > MAX_VALUE {
                return Err(format!(
                    "the scope's label {key} must have a value of 1 to {MAX_VALUE} bytes"
                ));
            }
            if value.contains([',', ';', '\0']) {
                return Err(format!(
                    "the scope's label {key} has a ',', a ';' or a NUL character in its value"
                ));
            }
        }
        if self.0.len() >= MAX_GROUPS {
            return Err(format!(
                "a scope has more than {MAX_GROUPS} groups; it can have at most {MAX_GROUPS}"
            ));
        }
        if self.0.iter().any(|g| g.labels == labels) {
            return Err("a scope has two groups with the same labels".to_string());
        }
        self.0.push(Group { labels, readonly });
        Ok(self)
    }

    /// The scope a `Pisa-Scope` header gives: groups separated by `;`, each
    /// `key=value` pairs separated by commas, each key once, and read-only
    /// if it starts with `readonly` and a space. A blank header is no scope.
    pub fn parse(header: &str) -> Result<Scope, String> {
        let mut scope = Scope::default();
        for group in header.split(';').map(str::trim).filter(|g| !g.is_empty()) {
            let (readonly, pairs) = match group.strip_prefix("readonly") {
                Some("") => {
                    return Err("Pisa-Scope's readonly group needs at least one pair".to_string());
                }
                Some(rest) if rest.starts_with(char::is_whitespace) => (true, rest),
                _ => (false, group),
            };
            let mut labels = BTreeMap::new();
            for pair in pairs.split(',').map(str::trim).filter(|p| !p.is_empty()) {
                let Some((key, value)) = pair.split_once('=') else {
                    return Err(format!(
                        "Pisa-Scope takes key=value pairs separated by commas, not {pair:?}"
                    ));
                };
                let (key, value) = (key.trim(), value.trim());
                if labels.insert(key.to_string(), value.to_string()).is_some() {
                    return Err(format!("Pisa-Scope names {key} twice in a group"));
                }
            }
            // A group of blank pairs is skipped, as a blank group is.
            if labels.is_empty() && !readonly {
                continue;
            }
            scope = scope.with(labels, readonly)?;
        }
        Ok(scope)
    }

    /// Whether the scope bounds nothing.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn groups(&self) -> &[Group] {
        &self.0
    }

    /// The labels of the first editable group, which a request's creations
    /// are stamped with.
    pub fn home(&self) -> Option<&BTreeMap<String, String>> {
        self.0.iter().find(|g| !g.readonly).map(|g| &g.labels)
    }

    /// Whether the scope has groups and none of them is editable: a request
    /// in it reads, and runs and keeps nothing.
    pub fn is_read_only(&self) -> bool {
        !self.is_empty() && self.home().is_none()
    }

    /// Whether the scope lets a request read what has `labels`: it bounds
    /// nothing, or some group has all its labels there.
    pub fn reads(&self, labels: &BTreeMap<String, String>) -> bool {
        self.is_empty() || self.0.iter().any(|g| g.matches(labels))
    }

    /// Whether the scope lets a request change what has `labels`: it bounds
    /// nothing, or some editable group has all its labels there.
    pub fn edits(&self, labels: &BTreeMap<String, String>) -> bool {
        self.is_empty() || self.0.iter().any(|g| !g.readonly && g.matches(labels))
    }

    /// Adds the home's labels to `labels`, refusing a label the request sets
    /// to another value than its scope does.
    pub fn merge_into(&self, labels: &mut BTreeMap<String, String>) -> Result<(), String> {
        if self.is_read_only() {
            return Err("the request's scope is read-only: it keeps nothing".to_string());
        }
        let Some(home) = self.home() else {
            return Ok(());
        };
        for (key, value) in home {
            match labels.get(key) {
                Some(other) if other != value => {
                    return Err(format!(
                        "label {key} is {value} in the request's scope, not {other}"
                    ));
                }
                _ => {
                    labels.insert(key.clone(), value.clone());
                }
            }
        }
        Ok(())
    }

    /// The first key of `keys` that an editable group has: a label edit can't
    /// touch it.
    pub fn touched<'a>(&self, keys: impl IntoIterator<Item = &'a String>) -> Option<&'a String> {
        keys.into_iter().find(|k| {
            self.0
                .iter()
                .any(|g| !g.readonly && g.labels.contains_key(*k))
        })
    }

    /// A text that is the same for equal scopes and differs otherwise: empty
    /// for no scope, the home's labels as JSON, in key order, or else the
    /// header.
    pub fn canonical(&self) -> String {
        if self.is_empty() {
            return String::new();
        }
        match self.home() {
            Some(home) => serde_json::to_string(home).unwrap_or_default(),
            None => self.header(),
        }
    }

    /// The header a client sends for the scope.
    pub fn header(&self) -> String {
        let groups: Vec<String> = self.0.iter().map(Group::header).collect();
        groups.join("; ")
    }

    /// Idempotency key `key` as it is stored for the scope, so that a key is
    /// unique within a scope: as it is without one, else after the scope and
    /// a space, which no key has.
    pub fn key(&self, key: &str) -> String {
        if self.is_empty() {
            key.to_string()
        } else {
            format!("{} {key}", self.canonical())
        }
    }
}

/// A scope is stored as the labels' JSON map if it is one editable group, or
/// none, as 1.0.0 stored it, and else as its header.
impl Serialize for Scope {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0.as_slice() {
            [] => BTreeMap::<String, String>::new().serialize(serializer),
            [group] if !group.readonly => group.labels.serialize(serializer),
            _ => self.header().serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for Scope {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Scope, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Stored {
            Labels(BTreeMap<String, String>),
            Header(String),
        }
        match Stored::deserialize(deserializer)? {
            Stored::Labels(labels) => Scope::new(labels),
            Stored::Header(header) => Scope::parse(&header),
        }
        .map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn a_header_parses_into_labels_and_back() {
        let scope = Scope::parse(" user=42, org=a=b ,").unwrap();
        assert_eq!(
            scope.home(),
            Some(&labels(&[("user", "42"), ("org", "a=b")]))
        );
        assert_eq!(scope.header(), "org=a=b,user=42");
        assert_eq!(Scope::parse(&scope.header()).unwrap(), scope);
        assert!(Scope::parse("").unwrap().is_empty());
        for bad in ["user", "user=", "us er=1", "user=1,user=2", "=1"] {
            assert!(Scope::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_scope_matches_and_stamps_labels() {
        let scope = Scope::parse("user=42").unwrap();
        assert!(scope.edits(&labels(&[("user", "42"), ("run", "1")])));
        assert!(!scope.edits(&labels(&[("user", "43")])));
        assert!(!scope.edits(&labels(&[])));
        assert!(Scope::default().edits(&labels(&[])));
        let mut created = labels(&[("run", "1")]);
        scope.merge_into(&mut created).unwrap();
        assert_eq!(created, labels(&[("run", "1"), ("user", "42")]));
        let mut other = labels(&[("user", "43")]);
        assert!(scope.merge_into(&mut other).is_err());
        let keys = ["run".to_string(), "user".to_string()];
        assert_eq!(scope.touched(&keys), Some(&keys[1]));
    }

    #[test]
    fn keys_are_unique_within_a_scope() {
        let scope = Scope::parse("user=42").unwrap();
        assert_eq!(Scope::default().key("k"), "k");
        assert_eq!(scope.key("k"), r#"{"user":"42"} k"#);
        assert_ne!(scope.key("k"), Scope::parse("user=43").unwrap().key("k"));
        assert_eq!(Scope::default().canonical(), "");
    }

    #[test]
    fn a_scope_parses_into_groups() {
        let s = Scope::parse("org=7,user=42; readonly public=true").unwrap();
        assert_eq!(s.groups().len(), 2);
        assert!(!s.groups()[0].readonly() && s.groups()[1].readonly());
        assert_eq!(s.home(), Some(&labels(&[("org", "7"), ("user", "42")])));
        assert_eq!(s.header(), "org=7,user=42; readonly public=true");
        // Blank groups are skipped, order is kept, pairs print in key order.
        let s = Scope::parse(" readonly  public=true ;; user=a,org=7 ").unwrap();
        assert_eq!(s.header(), "readonly public=true; org=7,user=a");
        assert_eq!(s.home(), Some(&labels(&[("org", "7"), ("user", "a")])));
        // A key named `readonly` is a pair.
        assert_eq!(
            Scope::parse("readonly=1").unwrap().home(),
            Some(&labels(&[("readonly", "1")]))
        );
        // A group of blank pairs is skipped, as a blank group is.
        for blank in [",", ", ,"] {
            assert_eq!(Scope::parse(blank).unwrap(), Scope::default(), "{blank:?}");
        }
        assert_eq!(
            Scope::parse("user=a; ,").unwrap(),
            Scope::parse("user=a").unwrap()
        );
        assert!(Scope::parse("readonly ,").is_err());
        let nine = (0..9)
            .map(|i| format!("k={i}"))
            .collect::<Vec<_>>()
            .join(";");
        for bad in [
            "readonly",
            "user=a; readonly",
            "user=a; user=a",
            "user=a; readonly user=a",
            "a=1; b",
            &nine,
        ] {
            assert!(Scope::parse(bad).is_err(), "{bad:?}");
        }
        assert!(Scope::new(labels(&[("user", "a;b")])).is_err());
        assert!(Scope::default().or_readonly(labels(&[])).is_err());
        assert_eq!(
            Scope::new(labels(&[("user", "a")]))
                .unwrap()
                .or_readonly(labels(&[("public", "true")]))
                .unwrap(),
            Scope::parse("user=a; readonly public=true").unwrap()
        );
    }

    #[test]
    fn groups_grant_reading_and_editing() {
        let s = Scope::parse("user=a; readonly public=true").unwrap();
        let (mine, shared, private) = (
            labels(&[("user", "a")]),
            labels(&[("user", "b"), ("public", "true")]),
            labels(&[("user", "b")]),
        );
        assert!(s.reads(&mine) && s.edits(&mine));
        assert!(s.reads(&shared) && !s.edits(&shared));
        assert!(!s.reads(&private) && !s.edits(&private));
        let none = Scope::default();
        assert!(none.reads(&private) && none.edits(&private));
        let ro = Scope::parse("readonly public=true").unwrap();
        assert!(ro.reads(&shared) && !ro.edits(&shared) && !ro.reads(&mine));
    }

    #[test]
    fn the_home_group_stamps_names_and_keys() {
        let plain = Scope::parse("user=a").unwrap();
        let s = Scope::parse("readonly public=true; user=a; team=x").unwrap();
        let mut l = labels(&[("run", "1")]);
        s.merge_into(&mut l).unwrap();
        assert_eq!(l, labels(&[("run", "1"), ("user", "a")]));
        assert!(s.merge_into(&mut labels(&[("user", "b")])).is_err());
        assert_eq!(s.canonical(), r#"{"user":"a"}"#);
        assert_eq!(s.canonical(), plain.canonical());
        assert_eq!(s.key("k"), plain.key("k"));
        let key = |k: &str| k.to_string();
        assert_eq!(s.touched([&key("team")]), Some(&key("team")));
        assert_eq!(s.touched([&key("user")]), Some(&key("user")));
        assert_eq!(s.touched([&key("public")]), None);
        // No editable group: no home, and its names are nobody's, not the unscoped ones.
        let ro = Scope::parse("readonly public=true").unwrap();
        assert_eq!(ro.home(), None);
        assert!(ro.merge_into(&mut labels(&[])).is_err());
        assert_eq!(ro.canonical(), "readonly public=true");
    }

    #[test]
    fn a_scope_without_an_editable_group_is_read_only() {
        for ro in [
            "readonly public=true",
            "readonly public=true; readonly user=a",
        ] {
            assert!(Scope::parse(ro).unwrap().is_read_only(), "{ro:?}");
        }
        for not in ["", "user=a", "readonly public=true; user=a"] {
            assert!(!Scope::parse(not).unwrap().is_read_only(), "{not:?}");
        }
    }

    #[test]
    fn one_group_is_stored_as_before() {
        let one = Scope::parse("user=a").unwrap();
        let two = Scope::parse("user=a; readonly public=true").unwrap();
        assert_eq!(
            serde_json::to_value(&one).unwrap(),
            serde_json::json!({"user": "a"})
        );
        assert_eq!(
            serde_json::to_value(&two).unwrap(),
            serde_json::json!("user=a; readonly public=true")
        );
        // What 1.0.0 queued.
        assert_eq!(
            serde_json::from_value::<Scope>(serde_json::json!({"user": "a"})).unwrap(),
            one
        );
        assert_eq!(
            serde_json::from_value::<Scope>(serde_json::json!({})).unwrap(),
            Scope::default()
        );
        assert_eq!(
            serde_json::from_value::<Scope>(serde_json::to_value(&two).unwrap()).unwrap(),
            two
        );
    }
}
