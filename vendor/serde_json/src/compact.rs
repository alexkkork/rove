//! ROVE-PATCH: the storage behind `Map` (without `preserve_order`).
//!
//! Upstream backs every JSON object with a `BTreeMap`, whose first leaf is a
//! full 11-slot node: 640 bytes for `<String, Value>` even when the object
//! has one key. The Rove client keeps many small objects for a whole session
//! (`{"$vector3": [..]}`, `{"$cframe": {"position": .., "rotation": ..}}`,
//! `{"$enum": ..}` in property maps, attributes and clones), so a 56-byte
//! entry paid for a 640-byte block.
//!
//! `CompactMap` keeps up to `SMALL_MAX` entries in one sorted `Vec`, sized to
//! fit, and switches to a boxed `BTreeMap` above that. It has the API subset
//! `map.rs` uses, with the same results: keys are unique and iterate in
//! sorted order, `insert` keeps the stored key and returns the old value,
//! collecting keeps the last value of a repeated key. Equality, hashing and
//! `Debug` go through the sorted entries, so they do not depend on which form
//! holds them. The type is three words, like `BTreeMap`, so `Value` stays 32
//! bytes.

use alloc::boxed::Box;
use alloc::collections::btree_map as std_btree;
use alloc::collections::BTreeMap;
use alloc::vec::{self, Vec};
use core::borrow::Borrow;
use core::fmt::{self, Debug};
use core::hash::{Hash, Hasher};
use core::iter::FusedIterator;
use core::{mem, slice};

/// Most entries kept in the sorted vector. An insert past this moves the map
/// to a `BTreeMap`; a removal that leaves `DEMOTE_AT` or fewer entries moves it
/// back. Inserting into 64 sorted entries moves at most 3.5 KB.
const SMALL_MAX: usize = 64;
const DEMOTE_AT: usize = SMALL_MAX / 2;
/// Below this length the vector grows one entry at a time (exactly sized);
/// above it, by half again, so building a larger map stays linear.
const EXACT_GROWTH_BELOW: usize = 8;

pub enum CompactMap<K, V> {
    Small(Vec<(K, V)>),
    Large(Box<BTreeMap<K, V>>),
}

const _: () = assert!(mem::size_of::<CompactMap<alloc::string::String, crate::Value>>() == 24);

impl<K, V> Default for CompactMap<K, V> {
    #[inline]
    fn default() -> Self {
        CompactMap::Small(Vec::new())
    }
}

#[inline]
fn search<K: Borrow<Q>, V, Q: ?Sized + Ord>(entries: &[(K, V)], key: &Q) -> Result<usize, usize> {
    entries.binary_search_by(|(existing, _)| existing.borrow().cmp(key))
}

impl<K: Ord, V> CompactMap<K, V> {
    /// An empty map with room for `capacity` entries (up to the small limit).
    #[inline]
    pub fn with_capacity(capacity: usize) -> Self {
        CompactMap::Small(Vec::with_capacity(capacity.min(SMALL_MAX)))
    }

    #[inline]
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    #[inline]
    pub fn len(&self) -> usize {
        match self {
            CompactMap::Small(entries) => entries.len(),
            CompactMap::Large(map) => map.len(),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn get<Q>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: ?Sized + Ord,
    {
        match self {
            CompactMap::Small(entries) => search(entries, key).ok().map(|index| &entries[index].1),
            CompactMap::Large(map) => map.get(key),
        }
    }

    #[inline]
    pub fn contains_key<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: ?Sized + Ord,
    {
        self.get(key).is_some()
    }

    #[inline]
    pub fn get_mut<Q>(&mut self, key: &Q) -> Option<&mut V>
    where
        K: Borrow<Q>,
        Q: ?Sized + Ord,
    {
        match self {
            CompactMap::Small(entries) => match search(entries, key) {
                Ok(index) => Some(&mut entries[index].1),
                Err(_) => None,
            },
            CompactMap::Large(map) => map.get_mut(key),
        }
    }

    #[inline]
    pub fn get_key_value<Q>(&self, key: &Q) -> Option<(&K, &V)>
    where
        K: Borrow<Q>,
        Q: ?Sized + Ord,
    {
        match self {
            CompactMap::Small(entries) => search(entries, key).ok().map(|index| {
                let (key, value) = &entries[index];
                (key, value)
            }),
            CompactMap::Large(map) => map.get_key_value(key),
        }
    }

    /// Room for one more entry in a small map that has `SMALL_MAX` or fewer.
    #[inline]
    fn grow(entries: &mut Vec<(K, V)>) {
        if entries.len() == entries.capacity() {
            let len = entries.len();
            let extra = if len < EXACT_GROWTH_BELOW { 1 } else { (len / 2).min(SMALL_MAX - len).max(1) };
            entries.reserve_exact(extra);
        }
    }

    /// Move a small map into a `BTreeMap` (before it exceeds `SMALL_MAX`).
    fn promote(&mut self) -> &mut BTreeMap<K, V> {
        if let CompactMap::Small(entries) = self {
            // Already sorted and unique.
            let map: BTreeMap<K, V> = mem::take(entries).into_iter().collect();
            *self = CompactMap::Large(Box::new(map));
        }
        match self {
            CompactMap::Large(map) => map,
            CompactMap::Small(_) => unreachable!(),
        }
    }

    /// After a removal: return a shrunken large map to the vector form, and
    /// release a small map's spare room once it is mostly empty.
    fn settle(&mut self) {
        match self {
            CompactMap::Large(map) if map.len() <= DEMOTE_AT => {
                let map = mem::take(&mut **map);
                let mut entries = Vec::with_capacity(map.len());
                entries.extend(map);
                *self = CompactMap::Small(entries);
            }
            CompactMap::Small(entries) if entries.capacity() > 4 && entries.len() <= entries.capacity() / 4 => {
                entries.shrink_to_fit();
            }
            _ => {}
        }
    }

    pub fn insert(&mut self, key: K, value: V) -> Option<V> {
        match self {
            CompactMap::Small(entries) => match search(entries, &key) {
                Ok(index) => Some(mem::replace(&mut entries[index].1, value)),
                Err(index) if entries.len() < SMALL_MAX => {
                    Self::grow(entries);
                    entries.insert(index, (key, value));
                    None
                }
                Err(_) => self.promote().insert(key, value),
            },
            CompactMap::Large(map) => map.insert(key, value),
        }
    }

    pub fn remove<Q>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: ?Sized + Ord,
    {
        self.remove_entry(key).map(|(_, value)| value)
    }

    pub fn remove_entry<Q>(&mut self, key: &Q) -> Option<(K, V)>
    where
        K: Borrow<Q>,
        Q: ?Sized + Ord,
    {
        let removed = match self {
            CompactMap::Small(entries) => match search(entries, key) {
                Ok(index) => Some(entries.remove(index)),
                Err(_) => None,
            },
            CompactMap::Large(map) => map.remove_entry(key),
        };
        if removed.is_some() {
            self.settle();
        }
        removed
    }

    /// Like `BTreeMap::append`: every entry of `other` moves here, replacing
    /// the value of a key both have; `other` is left empty.
    pub fn append(&mut self, other: &mut Self) {
        for (key, value) in mem::take(other) {
            self.insert(key, value);
        }
    }

    pub fn entry(&mut self, key: K) -> Entry<'_, K, V> {
        let found = match self {
            CompactMap::Small(entries) => Some(search(entries, &key)),
            CompactMap::Large(_) => None,
        };
        match (found, self) {
            (Some(Ok(index)), CompactMap::Small(entries)) => Entry::Occupied(OccupiedEntry::Small { entries, index }),
            (Some(Err(index)), map) => Entry::Vacant(VacantEntry::Small { map, key, index }),
            (_, CompactMap::Large(map)) => match map.entry(key) {
                std_btree::Entry::Vacant(entry) => Entry::Vacant(VacantEntry::Large(entry)),
                std_btree::Entry::Occupied(entry) => Entry::Occupied(OccupiedEntry::Large(entry)),
            },
            (_, CompactMap::Small(_)) => unreachable!(),
        }
    }

    pub fn retain<F>(&mut self, mut keep: F)
    where
        F: FnMut(&K, &mut V) -> bool,
    {
        match self {
            CompactMap::Small(entries) => entries.retain_mut(|(key, value)| keep(key, value)),
            CompactMap::Large(map) => map.retain(keep),
        }
        self.settle();
    }

    #[inline]
    pub fn iter(&self) -> Iter<'_, K, V> {
        match self {
            CompactMap::Small(entries) => Iter::Small(entries.iter()),
            CompactMap::Large(map) => Iter::Large(map.iter()),
        }
    }

    #[inline]
    pub fn iter_mut(&mut self) -> IterMut<'_, K, V> {
        match self {
            CompactMap::Small(entries) => IterMut::Small(entries.iter_mut()),
            CompactMap::Large(map) => IterMut::Large(map.iter_mut()),
        }
    }

    #[inline]
    pub fn keys(&self) -> Keys<'_, K, V> {
        Keys(self.iter())
    }

    #[inline]
    pub fn values(&self) -> Values<'_, K, V> {
        Values(self.iter())
    }

    #[inline]
    pub fn values_mut(&mut self) -> ValuesMut<'_, K, V> {
        ValuesMut(self.iter_mut())
    }

    #[inline]
    pub fn into_values(self) -> IntoValues<K, V> {
        IntoValues(self.into_iter())
    }
}

impl<K: Ord + Clone, V: Clone> Clone for CompactMap<K, V> {
    /// A copy is exactly sized, and a large map that has shrunk back to the
    /// small limit is copied as a vector.
    fn clone(&self) -> Self {
        match self {
            CompactMap::Small(entries) => CompactMap::Small(entries.clone()),
            CompactMap::Large(map) if map.len() <= SMALL_MAX => {
                let mut entries = Vec::with_capacity(map.len());
                entries.extend(map.iter().map(|(key, value)| (key.clone(), value.clone())));
                CompactMap::Small(entries)
            }
            CompactMap::Large(map) => CompactMap::Large(map.clone()),
        }
    }

    fn clone_from(&mut self, source: &Self) {
        *self = source.clone();
    }
}

impl<K: Ord + PartialEq, V: PartialEq> PartialEq for CompactMap<K, V> {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().eq(other.iter())
    }
}

impl<K: Ord + Eq, V: Eq> Eq for CompactMap<K, V> {}

impl<K: Ord + Hash, V: Hash> Hash for CompactMap<K, V> {
    /// What `BTreeMap` hashes: the length, then each entry in order.
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_usize(self.len());
        for entry in self.iter() {
            entry.hash(state);
        }
    }
}

impl<K: Ord + Debug, V: Debug> Debug for CompactMap<K, V> {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.debug_map().entries(self.iter()).finish()
    }
}

impl<K: Ord + Borrow<Q>, V, Q: ?Sized + Ord> core::ops::Index<&Q> for CompactMap<K, V> {
    type Output = V;
    /// Panics when the key is missing, like `BTreeMap`.
    #[inline]
    fn index(&self, key: &Q) -> &V {
        self.get(key).expect("no entry found for key")
    }
}

impl<K: Ord, V> FromIterator<(K, V)> for CompactMap<K, V> {
    /// Like `BTreeMap`: a repeated key keeps its last value.
    fn from_iter<T: IntoIterator<Item = (K, V)>>(iter: T) -> Self {
        let mut entries: Vec<(K, V)> = iter.into_iter().collect();
        if entries.len() > SMALL_MAX {
            return CompactMap::Large(Box::new(entries.into_iter().collect()));
        }
        // Stable sort, then keep the last of each run of equal keys.
        entries.sort_by(|left, right| left.0.cmp(&right.0));
        let mut kept: Vec<(K, V)> = Vec::with_capacity(entries.len());
        for entry in entries {
            match kept.last_mut() {
                Some(last) if last.0 == entry.0 => *last = entry,
                _ => kept.push(entry),
            }
        }
        kept.shrink_to_fit();
        CompactMap::Small(kept)
    }
}

impl<K: Ord, V> Extend<(K, V)> for CompactMap<K, V> {
    fn extend<T: IntoIterator<Item = (K, V)>>(&mut self, iter: T) {
        for (key, value) in iter {
            self.insert(key, value);
        }
    }
}

impl<K, V> IntoIterator for CompactMap<K, V> {
    type Item = (K, V);
    type IntoIter = IntoIter<K, V>;
    #[inline]
    fn into_iter(self) -> IntoIter<K, V> {
        match self {
            CompactMap::Small(entries) => IntoIter::Small(entries.into_iter()),
            CompactMap::Large(map) => IntoIter::Large((*map).into_iter()),
        }
    }
}

pub enum Entry<'a, K, V> {
    Vacant(VacantEntry<'a, K, V>),
    Occupied(OccupiedEntry<'a, K, V>),
}

pub enum VacantEntry<'a, K, V> {
    Small { map: &'a mut CompactMap<K, V>, key: K, index: usize },
    Large(std_btree::VacantEntry<'a, K, V>),
}

pub enum OccupiedEntry<'a, K, V> {
    Small { entries: &'a mut Vec<(K, V)>, index: usize },
    Large(std_btree::OccupiedEntry<'a, K, V>),
}

impl<'a, K: Ord, V> VacantEntry<'a, K, V> {
    #[inline]
    pub fn key(&self) -> &K {
        match self {
            VacantEntry::Small { key, .. } => key,
            VacantEntry::Large(entry) => entry.key(),
        }
    }

    pub fn insert(self, value: V) -> &'a mut V {
        match self {
            VacantEntry::Small { map, key, index } => {
                let fits = matches!(map, CompactMap::Small(entries) if entries.len() < SMALL_MAX);
                if !fits {
                    return map.promote().entry(key).or_insert(value);
                }
                match map {
                    CompactMap::Small(entries) => {
                        CompactMap::grow(entries);
                        entries.insert(index, (key, value));
                        &mut entries[index].1
                    }
                    CompactMap::Large(_) => unreachable!(),
                }
            }
            VacantEntry::Large(entry) => entry.insert(value),
        }
    }
}

impl<'a, K: Ord, V> OccupiedEntry<'a, K, V> {
    #[inline]
    pub fn key(&self) -> &K {
        match self {
            OccupiedEntry::Small { entries, index } => &entries[*index].0,
            OccupiedEntry::Large(entry) => entry.key(),
        }
    }

    #[inline]
    pub fn get(&self) -> &V {
        match self {
            OccupiedEntry::Small { entries, index } => &entries[*index].1,
            OccupiedEntry::Large(entry) => entry.get(),
        }
    }

    #[inline]
    pub fn get_mut(&mut self) -> &mut V {
        match self {
            OccupiedEntry::Small { entries, index } => &mut entries[*index].1,
            OccupiedEntry::Large(entry) => entry.get_mut(),
        }
    }

    #[inline]
    pub fn into_mut(self) -> &'a mut V {
        match self {
            OccupiedEntry::Small { entries, index } => &mut entries[index].1,
            OccupiedEntry::Large(entry) => entry.into_mut(),
        }
    }

    #[inline]
    pub fn insert(&mut self, value: V) -> V {
        mem::replace(self.get_mut(), value)
    }

    #[inline]
    pub fn remove(self) -> V {
        self.remove_entry().1
    }

    /// Like `BTreeMap`, a large map is not moved back to the vector form here
    /// (the entry borrows only the tree); a later removal or copy does it.
    pub fn remove_entry(self) -> (K, V) {
        match self {
            OccupiedEntry::Small { entries, index } => {
                let entry = entries.remove(index);
                if entries.capacity() > 4 && entries.len() <= entries.capacity() / 4 {
                    entries.shrink_to_fit();
                }
                entry
            }
            OccupiedEntry::Large(entry) => entry.remove_entry(),
        }
    }
}

#[derive(Clone, Debug)]
pub enum Iter<'a, K, V> {
    Small(slice::Iter<'a, (K, V)>),
    Large(std_btree::Iter<'a, K, V>),
}

impl<'a, K, V> Iterator for Iter<'a, K, V> {
    type Item = (&'a K, &'a V);
    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Iter::Small(iter) => iter.next().map(|(key, value)| (key, value)),
            Iter::Large(iter) => iter.next(),
        }
    }
    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            Iter::Small(iter) => iter.size_hint(),
            Iter::Large(iter) => iter.size_hint(),
        }
    }
}

impl<K, V> DoubleEndedIterator for Iter<'_, K, V> {
    #[inline]
    fn next_back(&mut self) -> Option<Self::Item> {
        match self {
            Iter::Small(iter) => iter.next_back().map(|(key, value)| (key, value)),
            Iter::Large(iter) => iter.next_back(),
        }
    }
}

impl<K, V> ExactSizeIterator for Iter<'_, K, V> {}
impl<K, V> FusedIterator for Iter<'_, K, V> {}

#[derive(Debug)]
pub enum IterMut<'a, K, V> {
    Small(slice::IterMut<'a, (K, V)>),
    Large(std_btree::IterMut<'a, K, V>),
}

impl<'a, K, V> Iterator for IterMut<'a, K, V> {
    type Item = (&'a K, &'a mut V);
    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            IterMut::Small(iter) => iter.next().map(|(key, value)| (&*key, value)),
            IterMut::Large(iter) => iter.next(),
        }
    }
    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            IterMut::Small(iter) => iter.size_hint(),
            IterMut::Large(iter) => iter.size_hint(),
        }
    }
}

impl<K, V> DoubleEndedIterator for IterMut<'_, K, V> {
    #[inline]
    fn next_back(&mut self) -> Option<Self::Item> {
        match self {
            IterMut::Small(iter) => iter.next_back().map(|(key, value)| (&*key, value)),
            IterMut::Large(iter) => iter.next_back(),
        }
    }
}

impl<K, V> ExactSizeIterator for IterMut<'_, K, V> {}
impl<K, V> FusedIterator for IterMut<'_, K, V> {}

#[derive(Debug)]
pub enum IntoIter<K, V> {
    Small(vec::IntoIter<(K, V)>),
    Large(std_btree::IntoIter<K, V>),
}

impl<K, V> Iterator for IntoIter<K, V> {
    type Item = (K, V);
    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            IntoIter::Small(iter) => iter.next(),
            IntoIter::Large(iter) => iter.next(),
        }
    }
    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            IntoIter::Small(iter) => iter.size_hint(),
            IntoIter::Large(iter) => iter.size_hint(),
        }
    }
}

impl<K, V> DoubleEndedIterator for IntoIter<K, V> {
    #[inline]
    fn next_back(&mut self) -> Option<Self::Item> {
        match self {
            IntoIter::Small(iter) => iter.next_back(),
            IntoIter::Large(iter) => iter.next_back(),
        }
    }
}

impl<K, V> ExactSizeIterator for IntoIter<K, V> {}
impl<K, V> FusedIterator for IntoIter<K, V> {}

macro_rules! projection {
    ($name:ident [$($lt:lifetime)?] ($inner:ty) => $item:ty, |$entry:pat_param| $out:expr, $($derive:ident),*) => {
        #[derive($($derive),*)]
        pub struct $name<$($lt,)? K, V>($inner);

        impl<$($lt,)? K, V> Iterator for $name<$($lt,)? K, V> {
            type Item = $item;
            #[inline]
            fn next(&mut self) -> Option<Self::Item> {
                self.0.next().map(|$entry| $out)
            }
            #[inline]
            fn size_hint(&self) -> (usize, Option<usize>) {
                self.0.size_hint()
            }
        }

        impl<$($lt,)? K, V> DoubleEndedIterator for $name<$($lt,)? K, V> {
            #[inline]
            fn next_back(&mut self) -> Option<Self::Item> {
                self.0.next_back().map(|$entry| $out)
            }
        }

        impl<$($lt,)? K, V> ExactSizeIterator for $name<$($lt,)? K, V> {}
        impl<$($lt,)? K, V> FusedIterator for $name<$($lt,)? K, V> {}
    };
}

projection!(Keys ['a] (Iter<'a, K, V>) => &'a K, |(key, _)| key, Clone, Debug);
projection!(Values ['a] (Iter<'a, K, V>) => &'a V, |(_, value)| value, Clone, Debug);
projection!(ValuesMut ['a] (IterMut<'a, K, V>) => &'a mut V, |(_, value)| value, Debug);
projection!(IntoValues [] (IntoIter<K, V>) => V, |(_, value)| value, Debug);
