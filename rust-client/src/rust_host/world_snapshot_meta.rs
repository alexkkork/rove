//! Snapshot metadata (everything in a world snapshot except its nodes and script
//! sources), with the large catalogs shared between a world and its copies.
//!
//! A live snapshot carries per-class catalogs (event signatures, class parents:
//! about 200 KB of JSON, around a megabyte once parsed) that never change after the
//! join. Every Actor fork used to hold its own deep copy, and each refresh compared
//! them with root's again. Values with more than 16 entries now live in one
//! reference-counted map: copies share it, a refresh only compares pointers, and a
//! write to one of them copies the map once for the writer.

use serde_json::{Map as JsonMap, Value as Json};
use std::rc::Rc;

static NULL: Json = Json::Null;

/// Source of `SnapshotMeta::generation`: every change takes a fresh number, so
/// two copies share one only while neither changed since one was made from the other.
static NEXT_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_generation() -> u64 {
    NEXT_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

#[derive(Clone, Default)]
pub struct SnapshotMeta {
    small: JsonMap<String, Json>,
    large: Rc<JsonMap<String, Json>>,
    /// Changes with every write (see `NEXT_GENERATION`); 0 only when empty and new.
    generation: u64,
}

/// Values worth sharing between copies instead of cloning.
pub(super) fn large_value(value: &Json) -> bool {
    match value {
        Json::Object(map) => map.len() > 16,
        Json::Array(items) => items.len() > 16,
        _ => false,
    }
}

impl SnapshotMeta {
    pub fn from_map(map: JsonMap<String, Json>) -> Self {
        let mut meta = Self::default();
        for (key, value) in map {
            meta.insert(key, value);
        }
        meta
    }

    pub fn get(&self, key: &str) -> Option<&Json> {
        self.small.get(key).or_else(|| self.large.get(key))
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.small.contains_key(key) || self.large.contains_key(key)
    }

    /// Mutable access to `key`'s value, like `Json`'s `IndexMut` (a missing key
    /// starts as null). A shared large value is copied for this world first.
    pub fn get_mut_or_null(&mut self, key: &str) -> &mut Json {
        self.generation = next_generation();
        if self.large.contains_key(key) {
            return Rc::make_mut(&mut self.large).get_mut(key).unwrap();
        }
        self.small.entry(key.to_owned()).or_insert(Json::Null)
    }

    pub fn insert(&mut self, key: String, value: Json) -> Option<Json> {
        self.generation = next_generation();
        if large_value(&value) {
            let old = self.small.remove(&key);
            let previous = Rc::make_mut(&mut self.large).insert(key, value);
            previous.or(old)
        } else {
            let old = if self.large.contains_key(&key) {
                Rc::make_mut(&mut self.large).remove(&key)
            } else {
                None
            };
            self.small.insert(key, value).or(old)
        }
    }

    pub fn remove(&mut self, key: &str) -> Option<Json> {
        self.generation = next_generation();
        let small = self.small.remove(key);
        if self.large.contains_key(key) {
            return Rc::make_mut(&mut self.large).remove(key).or(small);
        }
        small
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &Json)> {
        self.small.iter().chain(self.large.iter().filter(|(key, _)| !self.small.contains_key(*key)))
    }

    pub fn len(&self) -> usize {
        self.iter().count()
    }

    /// The whole metadata as one JSON object (copies everything).
    pub fn to_json(&self) -> Json {
        Json::Object(self.iter().map(|(key, value)| (key.clone(), value.clone())).collect())
    }

    /// Make this copy equal to `other`, sharing its large values: small values are
    /// compared one by one, the large map by pointer.
    pub fn sync_from(&mut self, other: &SnapshotMeta) {
        if self.generation == other.generation {
            return;
        }
        self.generation = other.generation;
        self.small.retain(|key, _| other.small.contains_key(key));
        for (key, value) in &other.small {
            if self.small.get(key) != Some(value) {
                self.small.insert(key.clone(), value.clone());
            }
        }
        if !Rc::ptr_eq(&self.large, &other.large) {
            self.large = other.large.clone();
        }
    }

    #[cfg(test)]
    pub(crate) fn shares_large_with(&self, other: &SnapshotMeta) -> bool {
        Rc::ptr_eq(&self.large, &other.large)
    }
}

impl std::ops::Index<&str> for SnapshotMeta {
    type Output = Json;
    fn index(&self, key: &str) -> &Json {
        self.get(key).unwrap_or(&NULL)
    }
}

impl std::ops::IndexMut<&str> for SnapshotMeta {
    fn index_mut(&mut self, key: &str) -> &mut Json {
        self.get_mut_or_null(key)
    }
}

impl std::fmt::Debug for SnapshotMeta {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn big() -> Json {
        Json::Object((0..20).map(|i| (format!("C{i}"), json!({"E":[i]}))).collect())
    }

    #[test]
    fn copies_share_large_values_until_written() {
        let mut root = SnapshotMeta::default();
        root.insert("class_event_signatures".into(), big());
        root.insert("sequence".into(), json!(1));
        let mut fork = root.clone();
        assert!(fork.shares_large_with(&root));
        assert_eq!(fork["class_event_signatures"]["C3"]["E"][0], json!(3));
        assert_eq!(fork["sequence"], json!(1));
        assert_eq!(fork["missing"], Json::Null);

        // Small writes in root keep sharing; a sync brings them over.
        root["sequence"] = json!(2);
        root.insert("display".into(), json!({"w":1}));
        assert!(fork.shares_large_with(&root));
        fork.sync_from(&root);
        assert_eq!(fork["sequence"], json!(2));
        assert_eq!(fork["display"]["w"], json!(1));
        assert_eq!(fork.len(), root.len());

        // A write to a large value copies it for the writer only.
        fork["class_event_signatures"]["C3"] = json!({"E":[99]});
        assert!(!fork.shares_large_with(&root));
        assert_eq!(root["class_event_signatures"]["C3"]["E"][0], json!(3));
        assert_eq!(fork["class_event_signatures"]["C3"]["E"][0], json!(99));
        fork.sync_from(&root);
        assert!(fork.shares_large_with(&root));
        assert_eq!(fork["class_event_signatures"]["C3"]["E"][0], json!(3));

        // A key keeps one value whether it is small or large.
        root.insert("class_event_signatures".into(), json!({"one":1}));
        assert_eq!(root["class_event_signatures"], json!({"one":1}));
        assert_eq!(root.iter().filter(|(k, _)| *k == "class_event_signatures").count(), 1);
        root.insert("class_event_signatures".into(), big());
        assert_eq!(root.iter().filter(|(k, _)| *k == "class_event_signatures").count(), 1);
        assert!(root.remove("class_event_signatures").is_some());
        assert!(!root.contains_key("class_event_signatures"));
        fork.sync_from(&root);
        assert!(!fork.contains_key("class_event_signatures"));
        // Writing a key through IndexMut on a missing key starts it as null.
        fork["new"]["nested"] = json!(true);
        assert_eq!(fork["new"], json!({"nested":true}));
    }
}
