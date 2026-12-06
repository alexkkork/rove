//! The vendored serde_json keeps small objects as a sorted vector instead of
//! a B-tree (vendor/serde_json/src/compact.rs). These tests run the same
//! operations on a `serde_json::Map` and on a `BTreeMap` (what upstream used)
//! and require the same results, order, equality, hashing and text, across
//! the sizes where the map changes form.
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};

type Reference = BTreeMap<String, Value>;

/// Small deterministic generator (xorshift), so failures reproduce.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn key(rng: &mut Rng, spread: u64) -> String {
    format!("k{}", rng.below(spread))
}

fn hash_of<T: Hash>(value: &T) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

fn same(map: &Map<String, Value>, reference: &Reference) {
    assert_eq!(map.len(), reference.len());
    assert_eq!(map.is_empty(), reference.is_empty());
    assert!(map.iter().eq(reference.iter()));
    assert!(map.iter().rev().eq(reference.iter().rev()));
    assert_eq!(map.iter().len(), reference.len());
    assert!(map.keys().eq(reference.keys()));
    assert!(map.values().eq(reference.values()));
    assert_eq!(format!("{map:?}"), format!("{reference:?}"));
    assert_eq!(serde_json::to_string(map).unwrap(), serde_json::to_string(reference).unwrap());
    let copy = map.clone();
    assert!(copy.iter().eq(reference.iter()));
    assert_eq!(&copy, map);
    assert_eq!(hash_of(&copy), hash_of(map));
    let rebuilt: Map<String, Value> = reference.clone().into_iter().collect();
    assert_eq!(&rebuilt, map);
    assert_eq!(hash_of(&rebuilt), hash_of(map));
}

#[test]
fn value_stays_four_words() {
    assert_eq!(std::mem::size_of::<Value>(), 32);
    assert_eq!(std::mem::size_of::<Map<String, Value>>(), 24);
}

#[test]
fn random_operations_match_a_btree_map_at_every_size() {
    for (seed, spread) in [(1u64, 4u64), (2, 20), (3, 70), (4, 150), (5, 400)] {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15 ^ seed);
        let mut map = Map::new();
        let mut reference = Reference::new();
        for step in 0..6000 {
            match rng.below(14) {
                0..=4 => {
                    let k = key(&mut rng, spread);
                    let v = json!(step);
                    assert_eq!(map.insert(k.clone(), v.clone()), reference.insert(k, v));
                }
                5 | 6 => {
                    let k = key(&mut rng, spread);
                    assert_eq!(map.remove(&k), reference.remove(&k));
                }
                7 => {
                    let k = key(&mut rng, spread);
                    assert_eq!(map.remove_entry(&k), reference.remove_entry(&k));
                }
                8 => {
                    let k = key(&mut rng, spread);
                    assert_eq!(map.get(&k), reference.get(&k));
                    assert_eq!(map.contains_key(&k), reference.contains_key(&k));
                    assert_eq!(map.get_key_value(&k), reference.get_key_value(&k));
                    if let (Some(a), Some(b)) = (map.get_mut(&k), reference.get_mut(&k)) {
                        *a = json!([step]);
                        *b = json!([step]);
                    }
                }
                9 => {
                    let k = key(&mut rng, spread);
                    let a = map.entry(k.clone()).and_modify(|v| *v = json!("m")).or_insert(json!(step));
                    let a = a.clone();
                    let b = reference.entry(k).and_modify(|v| *v = json!("m")).or_insert(json!(step)).clone();
                    assert_eq!(a, b);
                }
                10 => {
                    let k = key(&mut rng, spread);
                    let a = match map.entry(k.clone()) {
                        serde_json::map::Entry::Occupied(mut entry) => {
                            assert_eq!(entry.key(), &k);
                            let old = entry.insert(json!(-1));
                            if step % 2 == 0 { Some((old, Some(entry.remove()))) } else { Some((old, None)) }
                        }
                        serde_json::map::Entry::Vacant(entry) => {
                            assert_eq!(entry.key(), &k);
                            *entry.insert(json!(0)) = json!(step);
                            None
                        }
                    };
                    let b = match reference.entry(k) {
                        std::collections::btree_map::Entry::Occupied(mut entry) => {
                            let old = entry.insert(json!(-1));
                            if step % 2 == 0 { Some((old, Some(entry.remove()))) } else { Some((old, None)) }
                        }
                        std::collections::btree_map::Entry::Vacant(entry) => {
                            *entry.insert(json!(0)) = json!(step);
                            None
                        }
                    };
                    assert_eq!(a, b);
                }
                11 => {
                    let cut = rng.below(4);
                    map.retain(|k, v| { *v = json!(k.len()); k.len() as u64 % 4 != cut || k.ends_with('1') });
                    reference.retain(|k, v| { *v = json!(k.len()); k.len() as u64 % 4 != cut || k.ends_with('1') });
                }
                12 => {
                    let extra: Vec<(String, Value)> = (0..rng.below(30)).map(|i| (key(&mut rng, spread), json!(i))).collect();
                    let mut other: Map<String, Value> = extra.iter().cloned().collect();
                    let mut other_reference: Reference = extra.into_iter().collect();
                    if step % 2 == 0 {
                        map.append(&mut other);
                        reference.append(&mut other_reference);
                        assert!(other.is_empty());
                    } else {
                        map.extend(other);
                        reference.extend(other_reference);
                    }
                }
                _ => {
                    for (k, v) in map.iter_mut() {
                        if k.ends_with('3') { *v = json!(null) }
                    }
                    for (k, v) in reference.iter_mut() {
                        if k.ends_with('3') { *v = json!(null) }
                    }
                    for v in map.values_mut().rev().take(2) { *v = json!(true) }
                    for v in reference.values_mut().rev().take(2) { *v = json!(true) }
                }
            }
            if step % 97 == 0 {
                same(&map, &reference);
            }
        }
        same(&map, &reference);
        assert!(map.clone().into_iter().eq(reference.clone()));
        assert!(map.clone().into_values().eq(reference.clone().into_values()));
        map.clear();
        reference.clear();
        same(&map, &reference);
    }
}

#[test]
fn collecting_keeps_the_last_value_of_a_repeated_key() {
    for n in [0usize, 1, 5, 64, 65, 300] {
        let pairs: Vec<(String, Value)> = (0..n * 2).map(|i| (format!("{}", (i * 7) % n.max(1)), json!(i))).collect();
        let map: Map<String, Value> = pairs.iter().cloned().collect();
        let reference: Reference = pairs.into_iter().collect();
        same(&map, &reference);
    }
}

#[test]
fn parsed_and_built_objects_are_equal_and_print_the_same() {
    let text = r#"{"z":1,"a":{"$cframe":{"rotation":[1,0,0,0,1,0,0,0,1],"position":[1.5,2,3]}},"m":[{"b":2,"a":1}]}"#;
    let parsed: Value = serde_json::from_str(text).unwrap();
    let built = json!({"m": [{"a": 1, "b": 2}], "a": {"$cframe": {"position": [1.5, 2, 3], "rotation": [1, 0, 0, 0, 1, 0, 0, 0, 1]}}, "z": 1});
    assert_eq!(parsed, built);
    assert_eq!(hash_of(&parsed), hash_of(&built));
    assert_eq!(
        serde_json::to_string(&parsed).unwrap(),
        r#"{"a":{"$cframe":{"position":[1.5,2,3],"rotation":[1,0,0,0,1,0,0,0,1]}},"m":[{"a":1,"b":2}],"z":1}"#
    );
    assert_eq!(parsed["a"]["$cframe"]["position"][0], 1.5);
    let reference: BTreeMap<String, Value> = serde_json::from_str(text).unwrap();
    assert_eq!(format!("{:?}", parsed.as_object().unwrap()), format!("{reference:?}"));
}
