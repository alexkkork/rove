//! Load tests through the API, so creators can run them from CI:
//!
//! - `POST /api/v1/loadtests` starts one (scopes: control and execute, since
//!   it launches clients and runs Luau in them). The same guard as the app:
//!   Roblox must confirm the creator account can edit the experience.
//! - `GET /api/v1/loadtests` the running test (without its timeline) and the
//!   last reports (read).
//! - `GET /api/v1/loadtests/:id` the running test with its timeline, or a
//!   finished test's full report (read).
//! - `POST /api/v1/loadtests/stop` stops the running test (control).
//!
//! Accounts are named like everywhere in the API (label, user id or Rove
//! id), or `"accounts": "all"` for every signed-in account except the
//! creator's. Every string that leaves goes through the API's redaction.
use super::*;

pub fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/api/v1/loadtests", get(list).post(start))
        .route("/api/v1/loadtests/stop", post(stop))
        .route("/api/v1/loadtests/:id", get(one))
}

/// Every string in `v` scrubbed.
fn scrubbed(c: &Ctx, v: Value) -> Value {
    match v {
        Value::String(s) => Value::String(c.scrub(&s)),
        Value::Array(list) => Value::Array(list.into_iter().map(|x| scrubbed(c, x)).collect()),
        Value::Object(map) => Value::Object(map.into_iter().map(|(k, x)| (k, scrubbed(c, x))).collect()),
        other => other,
    }
}

/// Rove's internal account ids out, labels in.
fn public_run(c: &Ctx, mut v: Value) -> Value {
    for b in v["bots"].as_array_mut().into_iter().flatten() {
        if let Some(map) = b.as_object_mut() {
            map.remove("account");
        }
    }
    scrubbed(c, v)
}

fn account_list(b: &Value, key: &str) -> Result<Vec<String>, ApiError> {
    match &b[key] {
        Value::String(a) => Ok(vec![a.clone()]),
        Value::Number(n) => Ok(vec![n.to_string()]),
        Value::Array(list) => Ok(list.iter().map(|x| x.as_str().map(str::to_owned).unwrap_or_else(|| x.to_string())).collect()),
        Value::Null => Ok(vec![]),
        _ => Err(ApiError::bad(format!("{key} is an account name, a user id or a list of them"))),
    }
}

async fn start(AxState(app): AxState<Arc<App>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap, body: Bytes) -> Response {
    guarded(app, &headers, peer, "POST /loadtests", "control", |c| async move {
        if !c.key.has("execute") {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "missing_scope",
                "Load tests need a key with both the \"control\" and \"execute\" scopes (bots are clients that run Luau).",
            ));
        }
        let b = body_json(&body)?;
        c.limit("loadtest", 1.0 / 20.0, 5.0, "Too many load test starts; wait a little")?;
        let accounts = c.call("accounts_list", json!({})).await?.as_array().cloned().unwrap_or_default();
        let creator = account_list(&b, "creator_account")?;
        let [creator] = creator.as_slice() else {
            return Err(ApiError::bad("Name the creator account (the one that can edit the experience) with \"creator_account\""));
        };
        let creator = pick_accounts(&accounts, std::slice::from_ref(creator))?.remove(0);
        let ids = if b["accounts"] == "all" {
            accounts
                .iter()
                .filter(|a| a["status"] != "expired" && a["id"].as_str() != Some(creator.as_str()))
                .filter_map(|a| a["id"].as_str().map(str::to_owned))
                .collect()
        } else {
            let wanted = account_list(&b, "accounts")?;
            if wanted.is_empty() {
                return Err(ApiError::bad("Name the bot accounts with \"accounts\" (a list, or \"all\")"));
            }
            pick_accounts(&accounts, &wanted)?
        };
        let mut config = json!({
            "place_id": b["place_id"],
            "creator_account": creator,
            "accounts": ids,
            "bots": b["bots"],
            "minutes": b["minutes"],
        });
        for k in ["behaviour", "ramp", "server", "job_id", "server_clock", "join_gap_ms"] {
            if !b[k].is_null() {
                config[k] = b[k].clone();
            }
        }
        if !config["place_id"].is_u64() || !config["bots"].is_u64() || !config["minutes"].is_u64() {
            return Err(ApiError::bad("place_id, bots and minutes are whole numbers"));
        }
        let run = c.call("loadtest_start", json!({"config": config})).await?;
        Ok(reply(StatusCode::ACCEPTED, json!({
            "load_test": public_run(&c, run),
            "note": "Bots join over the ramp-up. Poll GET /api/v1/loadtests/<id>; when phase is \"done\" it returns the report.",
        })))
    })
    .await
}

async fn list(AxState(app): AxState<Arc<App>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap) -> Response {
    guarded(app, &headers, peer, "GET /loadtests", "read", |c| async move {
        let v = c.call("loadtest_status", json!({"since": u32::MAX})).await?;
        let run = match v["run"].clone() {
            Value::Null => Value::Null,
            r => public_run(&c, r),
        };
        Ok(reply(StatusCode::OK, json!({"running": run, "reports": scrubbed(&c, v["reports"].clone()), "limits": v["caps"]})))
    })
    .await
}

async fn one(AxState(app): AxState<Arc<App>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap, UrlPath(id): UrlPath<String>) -> Response {
    guarded(app, &headers, peer, "GET /loadtests/:id", "read", |c| async move {
        if id.is_empty() || id.len() > 40 || !id.chars().all(|ch| ch.is_ascii_alphanumeric()) {
            return Err(ApiError::bad("A load test id is letters and digits"));
        }
        let v = c.call("loadtest_status", json!({"since": 0})).await?;
        if v["run"]["id"] == id.as_str() && v["run"]["phase"] != "done" {
            return Ok(reply(StatusCode::OK, json!({"load_test": public_run(&c, v["run"].clone())})));
        }
        match c.call("loadtest_report", json!({"id": id})).await {
            Ok(report) => Ok(reply(StatusCode::OK, json!({"report": public_run(&c, report)}))),
            Err(_) => Err(ApiError::not_found("load_test_not_found", "No load test with that id (Rove keeps the last 10 reports while your session lasts)")),
        }
    })
    .await
}

async fn stop(AxState(app): AxState<Arc<App>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap) -> Response {
    guarded(app, &headers, peer, "POST /loadtests/stop", "control", |c| async move {
        let v = c.call("loadtest_stop", json!({})).await?;
        Ok(reply(StatusCode::OK, json!({"stopped": v["stopped"] == true,
            "note": "The bots leave within a few seconds; the report follows at GET /api/v1/loadtests/<id>."})))
    })
    .await
}
