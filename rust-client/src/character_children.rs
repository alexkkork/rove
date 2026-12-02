//! Bounded avatar header cache. Property reads still use the current world.
use rove_client_core::world::WorldView;
use serde_json::Value;

const MAX_CHILDREN: usize = 256;

#[derive(Debug, Default)]
pub(crate) struct CharacterChildren {
    character: Option<String>,
    ids: Vec<String>,
    sequence: u64,
    observed: u64,
    dirty: bool,
    bounded: bool,
    scans: u64,
}

impl CharacterChildren {
    pub fn observe(&mut self, sequence: u64, actions: Option<&[Value]>) {
        if sequence <= self.observed { return; }
        self.observed = sequence;
        let character = self.character.as_deref();
        self.dirty |= actions.is_none_or(|rows| rows.iter().any(|row| touches_character(row, character)));
    }

    pub fn get<'a>(&'a mut self, view: &WorldView, character: &str) -> Option<&'a [String]> {
        // A caller that skips receipt observation gets the conservative scan.
        let unobserved = view.sequence() != self.sequence && view.sequence() > self.observed;
        // A child that was removed or moved away (directly or with an ancestor) shows here.
        let stale = || !self.ids.iter().all(|id| view.parent(id) == Some(character));
        if self.character.as_deref() != Some(character) || self.dirty || unobserved || stale() {
            self.ids.clear();
            self.bounded = true;
            // World-ordered children from the child index (a scan of every record before).
            for node in view.child_nodes(character) {
                if self.ids.len() < MAX_CHILDREN { self.ids.push(node.id().to_owned()); }
                else { self.bounded = false; }
            }
            if !self.bounded { self.ids.clear(); }
            self.scans += 1;
            self.character = Some(character.to_owned());
            self.dirty = false;
        }
        self.sequence = view.sequence();
        self.bounded.then_some(self.ids.as_slice())
    }

    pub fn scans(&self) -> u64 { self.scans }
}

/// Whether a received action can add a child to `character` or replace it: a create under
/// it, or a Parent set into it. Children that leave (removed, or moved away directly or
/// with an ancestor) are found by `get` checking the cached list against the current world.
fn touches_character(row: &Value, character: Option<&str>) -> bool {
    let Some(character) = character else {
        return matches!(row["kind"].as_str(), Some("create" | "remove"))
            || (row["kind"] == "set" && (row["fields"].get("Parent").is_some()
                || row["fields"].get("Name").is_some()));
    };
    let names = |value: &Value| {
        value.as_str() == Some(character) || value.get("$ref").and_then(Value::as_str) == Some(character)
    };
    match row["kind"].as_str() {
        Some("create") => {
            let node = &row["node"];
            node["id"].as_str() == Some(character) || names(&node["parent"])
        }
        Some("remove" | "destroy" | "delete_pure_object") => row["id"].as_str() == Some(character),
        Some("set" | "set_property") => {
            let parent = row["fields"].get("Parent").or_else(|| {
                (row["property"].as_str().or_else(|| row["key"].as_str()) == Some("Parent")).then(|| &row["value"])
            });
            parent.is_some_and(|parent| names(parent) || row["id"].as_str() == Some(character))
        }
        // Events, attributes, tags, markers and the like never add a child.
        Some(_) | None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rove_client_core::world::WorldStore;
    use serde_json::json;

    fn world() -> WorldStore {
        WorldStore::from_snapshot(&json!({"version":1,"sequence":1,"nodes":[
            {"id":"char","class_name":"Model","parent":null,"properties":{}},
            {"id":"leg","class_name":"Part","parent":"char","name":"Left Leg","properties":{"Size":[1,2,1]}},
            {"id":"outside","class_name":"Part","parent":null,"properties":{}}
        ]})).unwrap()
    }

    #[test]
    fn property_receipts_reuse_headers_but_reads_see_new_values() {
        let mut world=world(); let mut cache=CharacterChildren::default();
        assert_eq!(cache.get(&world.view(),"char").unwrap(), &["leg"]);
        let actions=json!([{"sequence":2,"kind":"set","id":"leg","fields":{"Size":[1,4,1]}}]);
        world.apply_delta(&json!({"version":1,"delta":true,"sequence":2,"actions":actions})).unwrap();
        cache.observe(2,actions.as_array().map(Vec::as_slice));
        let view=world.view();
        assert_eq!(cache.get(&view,"char").unwrap(), &["leg"]);
        assert_eq!(view.get_property("leg","Size"),Some(json!([1,4,1])));
        assert_eq!(cache.scans(),1);
    }

    #[test]
    fn changes_elsewhere_keep_the_list_and_changes_here_refresh_it() {
        let mut world=world(); let mut cache=CharacterChildren::default();
        cache.get(&world.view(),"char");
        // Busy-game churn somewhere else: create, reparent and remove other instances.
        let actions=json!([
            {"sequence":2,"kind":"create","node":{"id":"spark","class_name":"Part","parent":null,"properties":{}}},
            {"sequence":3,"kind":"set","id":"spark","fields":{"Parent":{"$ref":"outside"}}},
            {"sequence":4,"kind":"set","id":"outside","fields":{"Name":"Renamed"}}
        ]);
        world.apply_delta(&json!({"version":1,"delta":true,"sequence":4,"actions":actions})).unwrap();
        cache.observe(4,actions.as_array().map(Vec::as_slice));
        assert_eq!(cache.get(&world.view(),"char").unwrap(), &["leg"]);
        assert_eq!(cache.scans(),1, "unrelated changes reuse the list");
        // A new child of the character is picked up.
        let actions=json!([{"sequence":5,"kind":"create","node":{"id":"arm","class_name":"Part","parent":"char","properties":{}}}]);
        world.apply_delta(&json!({"version":1,"delta":true,"sequence":5,"actions":actions})).unwrap();
        cache.observe(5,actions.as_array().map(Vec::as_slice));
        assert_eq!(cache.get(&world.view(),"char").unwrap(), &["leg","arm"]);
        // A child moved away is seen by the check, even from an unrelated-looking batch.
        let actions=json!([{"sequence":6,"kind":"set","id":"arm","fields":{"Parent":{"$ref":"outside"}}}]);
        world.apply_delta(&json!({"version":1,"delta":true,"sequence":6,"actions":actions})).unwrap();
        cache.observe(6,actions.as_array().map(Vec::as_slice));
        assert_eq!(cache.get(&world.view(),"char").unwrap(), &["leg"]);
        // A removed child too.
        let actions=json!([{"sequence":7,"kind":"remove","id":"leg"}]);
        world.apply_delta(&json!({"version":1,"delta":true,"sequence":7,"actions":actions})).unwrap();
        cache.observe(7,actions.as_array().map(Vec::as_slice));
        assert!(cache.get(&world.view(),"char").unwrap().is_empty());
    }

    #[test]
    fn topology_and_unobserved_revisions_invalidate() {
        let mut world=world(); let mut cache=CharacterChildren::default();
        cache.get(&world.view(),"char");
        let actions=json!([{"sequence":2,"kind":"set","id":"outside","fields":{"Parent":{"$ref":"char"}}}]);
        world.apply_delta(&json!({"version":1,"delta":true,"sequence":2,"actions":actions})).unwrap();
        cache.observe(2,actions.as_array().map(Vec::as_slice));
        assert_eq!(cache.get(&world.view(),"char").unwrap().len(),2);
        assert_eq!(cache.scans(),2);
        world.apply_delta(&json!({"version":1,"delta":true,"sequence":3,"actions":[{"sequence":3,"kind":"remove","id":"leg"}]})).unwrap();
        assert_eq!(cache.get(&world.view(),"char").unwrap(), &["outside"]);
        assert_eq!(cache.scans(),3);
        assert!(cache.get(&world.view(),"other-character").unwrap().is_empty());
    }

    #[test]
    fn oversized_character_falls_back_without_truncating_physics_inputs() {
        let nodes=(0..=MAX_CHILDREN).map(|i|json!({"id":i.to_string(),"class_name":"Part","parent":"char","properties":{}})).collect::<Vec<_>>();
        let world=WorldStore::from_snapshot(&json!({"version":1,"sequence":1,"nodes":nodes})).unwrap();
        let mut cache=CharacterChildren::default();
        assert!(cache.get(&world.view(),"char").is_none());
        assert!(cache.ids.is_empty());
    }
}
