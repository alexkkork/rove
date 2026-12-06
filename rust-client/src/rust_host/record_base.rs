//! A clone's values from its received source, kept packed.
//!
//! `Instance:Clone()` of a received instance used to copy every value of the
//! source's record into the clone as JSON (Grow a Garden: ~11k clones, each
//! ~1.4 KiB of property maps). A `RecordBase` keeps those values in the
//! received store's compact typed encoding instead (a Part's dozen values
//! take a few hundred bytes), decodes one when it is read and keeps the
//! decoded value, so a `&Value` can be handed out like from a map. It holds
//! no reference to the record itself, which the store may replace or drop.
//!
//! A base serves only the keys whose packed value decodes to exactly the
//! value the clone got; any other value, and every value the clone changes,
//! stays the clone's own JSON in `PropertyMap`.
use super::property_map::Shared;
use crate::engine_world_projection::ProjectedNode;
use rove_client_core::{world::RecordMark, PackedValues};
use serde_json::{Map, Value};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::{Rc, Weak};

/// Property names interned once per thread (they come from the schema, a few
/// thousand at most); past this many, clones keep their values as JSON.
const MAX_NAMES: usize = 1 << 16;

thread_local! {
    static NAMES: RefCell<HashMap<&'static str, &'static String>> = RefCell::new(HashMap::new());
    /// Key lists by their interned name addresses; clones of one class
    /// usually have the same keys.
    static KEY_LISTS: RefCell<HashMap<Box<[usize]>, Weak<[&'static String]>>> = RefCell::new(HashMap::new());
}

fn intern(name: &str) -> Option<&'static String> {
    NAMES.with(|names| {
        let mut names = names.borrow_mut();
        if let Some(existing) = names.get(name) {
            return Some(*existing);
        }
        if names.len() >= MAX_NAMES {
            return None;
        }
        let leaked: &'static String = Box::leak(Box::new(name.to_owned()));
        names.insert(leaked.as_str(), leaked);
        Some(leaked)
    })
}

fn key_list(keys: Vec<&'static String>) -> Rc<[&'static String]> {
    let addresses: Box<[usize]> = keys.iter().map(|key| *key as *const String as usize).collect();
    KEY_LISTS.with(|lists| {
        let mut lists = lists.borrow_mut();
        if let Some(list) = lists.get(&addresses).and_then(Weak::upgrade) {
            return list;
        }
        if lists.len() >= 4096 {
            lists.retain(|_, list| list.strong_count() > 0);
        }
        let list: Rc<[&'static String]> = keys.into();
        lists.insert(addresses, Rc::downgrade(&list));
        list
    })
}

pub struct RecordBase {
    values: PackedValues,
    /// Sorted; the keys this base answers, each one present in `values`.
    keys: Rc<[&'static String]>,
    /// Decoded values by key index, sorted by index. Entries are never
    /// removed or replaced, so references into the boxes stay valid while
    /// `self` does.
    decoded: RefCell<Vec<(u16, Box<Value>)>>,
}

impl std::fmt::Debug for RecordBase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecordBase").field("keys", &self.keys.len()).finish()
    }
}

impl RecordBase {
    /// A base for the entries of `section` (a received source's full
    /// properties) except `Name` and `Parent`, which a clone never takes over,
    /// and values equal to the class default in `defaults`, which a clone
    /// reads from there as before (so `PropertyMap::local` is what
    /// `from_full` would own). None when there is nothing to keep or the
    /// values cannot be packed.
    pub fn new(section: &Map<String, Value>, defaults: Option<&'static Map<String, Value>>) -> Option<Self> {
        let default = |key: &str| defaults.and_then(|d| d.get(key)).and_then(|record| record.get("value"));
        let kept: Map<String, Value> = section
            .iter()
            .filter(|(key, value)| *key != "Name" && *key != "Parent" && default(key) != Some(*value))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        if kept.is_empty() || kept.len() > u16::MAX as usize {
            return None;
        }
        let values = PackedValues::pack(&kept).ok()?;
        let mut keys = Vec::with_capacity(kept.len());
        for (key, value) in &kept {
            // Only values that decode exactly as they came.
            if values.get(key).as_ref() == Some(value) {
                keys.push(intern(key)?);
            }
        }
        // `kept` iterates in sorted order already.
        debug_assert!(keys.windows(2).all(|pair| pair[0] < pair[1]));
        Some(Self { values, keys: key_list(keys), decoded: RefCell::new(Vec::new()) })
    }

    fn index(&self, key: &str) -> Option<usize> {
        self.keys.binary_search_by(|probe| probe.as_str().cmp(key)).ok()
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.index(key).is_some()
    }

    pub fn len(&self) -> usize {
        self.keys.len()
    }

    fn decoded_at(&self, index: usize) -> Option<&Value> {
        let tag = index as u16;
        let decoded = self.decoded.borrow();
        let position = decoded.binary_search_by_key(&tag, |(at, _)| *at).ok()?;
        let value: *const Value = &*decoded[position].1;
        // SAFETY: the box is owned by `decoded`, which never removes or
        // replaces an entry while `self` lives; moving the Vec's elements on
        // insertion does not move the boxed value.
        Some(unsafe { &*value })
    }

    fn decode(&self, index: usize) -> Value {
        // Checked when the base was made: every key decodes to a value.
        self.values.get(self.keys[index]).unwrap_or(Value::Null)
    }

    fn at(&self, index: usize) -> &Value {
        if let Some(value) = self.decoded_at(index) {
            return value;
        }
        let decoded = Box::new(self.decode(index));
        let value: *const Value = &*decoded;
        let tag = index as u16;
        let mut entries = self.decoded.borrow_mut();
        let position = entries.binary_search_by_key(&tag, |(at, _)| *at).unwrap_err();
        entries.insert(position, (tag, decoded));
        // SAFETY: as in `decoded_at`.
        unsafe { &*value }
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        self.index(key).map(|index| self.at(index))
    }

    /// The value for `key` without keeping a decoded copy.
    pub fn peek(&self, key: &str) -> Option<std::borrow::Cow<'_, Value>> {
        let index = self.index(key)?;
        Some(match self.decoded_at(index) {
            Some(value) => std::borrow::Cow::Borrowed(value),
            None => std::borrow::Cow::Owned(self.decode(index)),
        })
    }

    pub fn keys(&self) -> impl Iterator<Item = &String> + '_ {
        self.keys.iter().copied()
    }

    /// All entries in sorted key order (decodes and keeps every value).
    pub fn iter(&self) -> impl Iterator<Item = (&String, &Value)> + '_ {
        (0..self.keys.len()).map(move |index| (self.keys[index], self.at(index)))
    }

    /// Tests: values decoded so far.
    #[cfg(test)]
    pub fn decoded_len(&self) -> usize {
        self.decoded.borrow().len()
    }
}

thread_local! {
    static DISABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Tests: clone as before bases (each clone's values as JSON), to compare
/// against.
#[cfg(test)]
pub fn set_disabled(disabled: bool) {
    DISABLED.with(|cell| cell.set(disabled));
}

pub fn enabled() -> bool {
    !DISABLED.with(std::cell::Cell::get)
}

/// The base for a clone of `source` (see `RecordBase::new`), shared with the
/// other live clones made from that same record.
pub fn base_for(
    source: &str,
    record: &ProjectedNode,
    section: &Map<String, Value>,
    defaults: Option<&'static Map<String, Value>>,
) -> Option<Rc<Shared>> {
    thread_local! {
        static BASES: RefCell<HashMap<String, (RecordMark, Weak<Shared>)>> = RefCell::new(HashMap::new());
    }
    BASES.with(|bases| {
        let mut bases = bases.borrow_mut();
        if let Some((mark, base)) = bases.get(source) {
            if let Some(base) = base.upgrade().filter(|_| mark.is(record.raw())) {
                return Some(base);
            }
        }
        if bases.len() >= 4096 {
            bases.retain(|_, (_, base)| base.strong_count() > 0);
        }
        let shared = Rc::new(Shared::Record(RecordBase::new(section, defaults)?));
        bases.insert(source.to_owned(), (record.raw().record_mark(), Rc::downgrade(&shared)));
        Some(shared)
    })
}
