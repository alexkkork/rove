# local serde_json patch

Upstream: serde_json 1.0.154 (the version every Cargo.lock in this repository pins). Original MIT/Apache licenses are retained. The upstream test suite and dev-dependencies are left out of the manifest.

The change: without the `preserve_order` feature, `Map` is backed by `src/compact.rs` instead of `BTreeMap`. Up to 64 entries live in one sorted vector, sized to fit; an insert past that moves the map to a boxed `BTreeMap`, and a removal that leaves 32 or fewer moves it back. `map.rs` only swaps the type names (`btree_map`/`BTreeMap` now refer to the compact type) and passes `with_capacity` through. `lib.rs` declares the module.

Why: a `BTreeMap<String, Value>` allocates a full 11-slot leaf (640 bytes) for even one entry. The client keeps many small objects for a whole session (`{"$vector3": ..}`, `{"$cframe": {"position": .., "rotation": ..}}`, `{"$enum": ..}` in property maps, attributes, clones and received records). In the offline world bench, B-tree nodes and the values copied into them were 137 MB of a 219 MB heap.

Behaviour is unchanged: keys stay unique and sorted, so iteration, serialization and `Debug` output are identical; `insert` keeps the stored key and returns the old value; collecting keeps the last value of a repeated key; equality and hashing go through the sorted entries, so they do not depend on which form holds them. `Map` is still three words and `Value` 32 bytes (checked at compile time). The `preserve_order` (IndexMap) path is untouched.

`rust-client/src/json_map_tests.rs` runs random operation sequences on this `Map` and on a `BTreeMap` side by side, across the sizes where the form changes, and requires identical results.
