// The in-game chat Rove keeps for each account and place. The client engine
// (rust-client, rust_host/text_chat.rs) writes every message a client sees or
// sends as one JSON line to `<chat folder>/<account user id>/<place id>.jsonl`
// and keeps the last 2,000 per file; the folder is the profile's (the
// desktop app's data folder, or the visitor's own profile on rove-web), given
// to clients as ROVE_CHAT_HISTORY_DIR. This only reads it, for the app's chat
// view.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// Messages one answer returns at most.
pub const MAX_LIMIT: usize = 2000;
const FILE_LIMIT: u64 = 16 * 1024 * 1024;

fn number_name(path: &Path) -> Option<i64> {
    let name = path.file_stem()?.to_str()?;
    name.parse::<i64>().ok().filter(|n| *n > 0)
}

fn place_files(root: &Path, user: i64) -> Vec<(i64, PathBuf)> {
    std::fs::read_dir(root.join(user.to_string()))
        .map(|dir| {
            dir.filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
                .filter_map(|p| Some((number_name(&p)?, p)))
                .collect()
        })
        .unwrap_or_default()
}

fn entries(path: &Path) -> Vec<Value> {
    if std::fs::metadata(path).map_or(true, |m| m.len() > FILE_LIMIT) {
        return Vec::new();
    }
    std::fs::read_to_string(path)
        .map(|text| text.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).filter(Value::is_object).collect())
        .unwrap_or_default()
}

/// What is kept: every account and place with a count and the newest time
/// (`places`), and for one account (and place, or all its places) the
/// messages at or after `since` (Unix seconds), the last `limit`, oldest first.
pub fn read(root: &Path, user: Option<i64>, place: Option<i64>, since: Option<f64>, limit: usize) -> Value {
    let mut places = Vec::new();
    let users: Vec<i64> = std::fs::read_dir(root)
        .map(|dir| dir.filter_map(Result::ok).filter_map(|e| number_name(&e.path())).collect())
        .unwrap_or_default();
    let mut messages = Vec::new();
    for u in users {
        for (p, path) in place_files(root, u) {
            let list = entries(&path);
            let last = list.iter().filter_map(|e| e["time"].as_f64()).fold(0.0, f64::max);
            places.push(json!({ "user_id": u, "place_id": p, "messages": list.len(), "last_time": last }));
            if Some(u) == user && place.is_none_or(|want| want == p) {
                messages.extend(list.into_iter().filter(|e| since.is_none_or(|s| e["time"].as_f64().is_some_and(|t| t >= s))));
            }
        }
    }
    messages.sort_by(|a, b| a["time"].as_f64().unwrap_or(0.0).total_cmp(&b["time"].as_f64().unwrap_or(0.0)));
    let skip = messages.len().saturating_sub(limit.clamp(1, MAX_LIMIT));
    places.sort_by(|a, b| b["last_time"].as_f64().unwrap_or(0.0).total_cmp(&a["last_time"].as_f64().unwrap_or(0.0)));
    json!({ "places": places, "messages": messages.split_off(skip) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_one_place_or_every_place_of_an_account() {
        let root = std::env::temp_dir().join(format!("rove-chat-history-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("7")).unwrap();
        std::fs::write(root.join("7/100.jsonl"), "{\"time\":1,\"text\":\"a\"}\n{\"time\":3,\"text\":\"c\"}\nnot json\n").unwrap();
        std::fs::write(root.join("7/200.jsonl"), "{\"time\":2,\"text\":\"b\"}\n").unwrap();
        let one = read(&root, Some(7), Some(100), None, 50);
        assert_eq!(one["messages"].as_array().unwrap().len(), 2);
        let all = read(&root, Some(7), None, Some(2.0), 50);
        let texts: Vec<_> = all["messages"].as_array().unwrap().iter().map(|e| e["text"].as_str().unwrap()).collect();
        assert_eq!(texts, ["b", "c"]);
        assert_eq!(all["places"].as_array().unwrap().len(), 2);
        assert_eq!(all["places"][0]["place_id"], 100);
        let _ = std::fs::remove_dir_all(&root);
    }
}
