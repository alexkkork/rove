//! Owner-mode commands (ROVE_WEB_OWNER_VAULT): the account commands the app
//! already uses, answered from the on-disk vault, plus paged/bulk ones for a
//! vault of up to a million accounts, file import and export.

use crate::owner::{self, Filter, OwnerVault, Patch, Selection};
use crate::owner_check;
use crate::{arg, fail, ok, to_value, util, App, Res, Session};
use axum::{
    extract::{Query, State as AxState},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{atomic::Ordering, Arc},
};

/// What `accounts_list` returns in owner mode: the first accounts in list
/// order, so pages that pick from a short list (servers, friends, the
/// command palette, the wizard) keep working without loading a million.
const HEAD: usize = 500;

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Res<T> + Send + 'static) -> Res<T> {
    tokio::task::spawn_blocking(f).await.map_err(|e| format!("vault task failed: {e}"))?
}

fn head(v: &Arc<OwnerVault>) -> Res<Value> {
    let (_, rows) = v.page(&Filter::default(), 0, HEAD)?;
    to_value(rows)
}

fn changed(s: &Session) {
    s.emit("rove://vault-changed", Value::Null);
}

fn emitter(s: &Arc<Session>) -> owner_check::Emit {
    let s = s.clone();
    Arc::new(move |event, payload| s.emit(event, payload))
}

fn start_checks(app: &Arc<App>, s: &Arc<Session>, v: &Arc<OwnerVault>, args: &Value, small: bool) {
    let concurrency = args.get("concurrency").and_then(Value::as_u64).unwrap_or(4) as usize;
    let rate = args.get("rate").and_then(Value::as_f64).unwrap_or(5.0);
    owner_check::start(v.clone(), app.rbx.clone(), emitter(s), concurrency, rate, small);
}

/// `None`: not an owner command; the normal handler answers it.
pub async fn run(app: &Arc<App>, s: &Arc<Session>, v: &Arc<OwnerVault>, cmd: &str, args: &Value) -> Option<Res<Value>> {
    let v = v.clone();
    Some(match cmd {
        // ----- the app's usual account commands -----
        "accounts_list" => blocking(move || head(&v)).await,
        "accounts_add" => accounts_add(app, s, &v, args).await,
        "accounts_update" => {
            let (ids, patch) = match (arg::<Vec<String>>(args, "ids"), arg::<Patch>(args, "patch")) {
                (Ok(i), Ok(p)) => (i, p),
                (Err(e), _) | (_, Err(e)) => return Some(Err(e)),
            };
            let r = blocking(move || {
                v.update(&Selection { ids: Some(ids), ..Default::default() }, &patch)?;
                head(&v)
            })
            .await;
            changed(s);
            r
        }
        "accounts_reorder" => match arg::<Vec<String>>(args, "ids") {
            Ok(ids) => blocking(move || {
                v.reorder(&ids)?;
                head(&v)
            })
            .await,
            Err(e) => Err(e),
        },
        "accounts_remove" => match arg::<Vec<String>>(args, "ids") {
            Ok(ids) => {
                let r = blocking(move || {
                    v.remove(&Selection { ids: Some(ids), ..Default::default() })?;
                    head(&v)
                })
                .await;
                changed(s);
                r
            }
            Err(e) => Err(e),
        },
        "accounts_check" => {
            // Queued as a background job, not one request per account.
            let ids: Vec<String> = arg(args, "ids").unwrap_or_default();
            let sel = if ids.is_empty() {
                Selection { filter: Some(Filter::default()), first: Some(HEAD), ..Default::default() }
            } else {
                Selection { ids: Some(ids), ..Default::default() }
            };
            let v2 = v.clone();
            match blocking(move || v2.queue_checks(&sel)).await {
                Ok(n) => {
                    start_checks(app, s, &v, args, n <= 200);
                    blocking(move || head(&v)).await
                }
                Err(e) => Err(e),
            }
        }
        "accounts_info" => {
            let ids = match blocking(move || Ok(v.page(&Filter::default(), 0, 100)?.1)).await {
                Ok(rows) => rows.into_iter().map(|a| a.id).collect(),
                Err(e) => return Some(Err(e)),
            };
            page_info(app, s, ids).await
        }

        // ----- owner vault -----
        "vault_info" => {
            let stats = match blocking({
                let v = v.clone();
                move || v.stats()
            })
            .await
            {
                Ok(x) => x,
                Err(e) => return Some(Err(e)),
            };
            let check = owner_check::status(&v);
            Ok(json!({"owner": true, "stats": stats, "check": check}))
        }
        "vault_page" => {
            let filter: Filter = arg(args, "filter").unwrap_or_default();
            let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(100) as usize;
            blocking(move || {
                let (total, rows) = v.page(&filter, offset, limit)?;
                Ok(json!({"total": total, "offset": offset, "rows": rows}))
            })
            .await
        }
        "vault_views" => match arg::<Vec<String>>(args, "ids") {
            Ok(ids) => blocking(move || to_value(v.views_by_ids(&ids[..ids.len().min(owner::MAX_PAGE)])?)).await,
            Err(e) => Err(e),
        },
        "vault_count" => match arg::<Selection>(args, "selection") {
            Ok(sel) => blocking(move || Ok(json!(v.selection_count(&sel)?))).await,
            Err(e) => Err(e),
        },
        "vault_update" => match (arg::<Selection>(args, "selection"), arg::<Patch>(args, "patch")) {
            (Ok(sel), Ok(patch)) => {
                let r = blocking(move || Ok(json!({"changed": v.update(&sel, &patch)?}))).await;
                changed(s);
                r
            }
            (Err(e), _) | (_, Err(e)) => Err(e),
        },
        "vault_remove" => match arg::<Selection>(args, "selection") {
            Ok(sel) => {
                let r = blocking(move || Ok(json!({"removed": v.remove(&sel)?}))).await;
                changed(s);
                r
            }
            Err(e) => Err(e),
        },
        "vault_check" => match arg::<Selection>(args, "selection") {
            Ok(sel) => {
                let v2 = v.clone();
                match blocking(move || v2.queue_checks(&sel)).await {
                    Ok(n) => {
                        start_checks(app, s, &v, args, n <= 200);
                        Ok(owner_check::status(&v))
                    }
                    Err(e) => Err(e),
                }
            }
            Err(e) => Err(e),
        },
        "vault_check_resume" => {
            let n = v.queued().unwrap_or(0);
            if n > 0 {
                start_checks(app, s, &v, args, n <= 200);
            }
            Ok(owner_check::status(&v))
        }
        "vault_check_cancel" => {
            v.check.cancel.store(true, Ordering::SeqCst);
            let v2 = v.clone();
            let r = blocking(move || v2.clear_queue()).await;
            changed(s);
            r.map(|_| owner_check::status(&v))
        }
        "vault_check_status" => Ok(owner_check::status(&v)),
        // Avatars and presence for the rows on screen only.
        "vault_page_info" => match arg::<Vec<String>>(args, "ids") {
            Ok(ids) => page_info(app, s, ids.into_iter().take(200).collect()).await,
            Err(e) => Err(e),
        },
        _ => return None,
    })
}

/// The paste box: a few cookies, each checked with Roblox before it's kept.
async fn accounts_add(app: &Arc<App>, s: &Arc<Session>, v: &Arc<OwnerVault>, args: &Value) -> Res<Value> {
    let cookies: Vec<String> = arg(args, "cookies")?;
    let group: Option<String> = arg(args, "group")?;
    let group = group.unwrap_or_default().trim().chars().take(32).collect::<String>();
    if cookies.len() > 200 {
        return Err("Paste up to 200 here; import a file for more".into());
    }
    let mut results = Vec::new();
    for (index, raw) in cookies.iter().enumerate() {
        let Some(line) = owner::parse_line(raw) else {
            results.push(json!({"index": index, "ok": false, "error": "That doesn't look like a .ROBLOSECURITY cookie"}));
            continue;
        };
        if line.cookie.contains(owner::FAKE_MARKER) {
            results.push(json!({"index": index, "ok": false, "error": "That is a test cookie"}));
            continue;
        }
        match app.rbx.authenticated(&line.cookie).await {
            Ok((user_id, name, display_name)) => {
                let robux = app.rbx.robux(&line.cookie, user_id).await;
                let (v2, cookie, n, d, g) = (v.clone(), line.cookie.clone(), name.clone(), display_name.clone(), group.clone());
                match blocking(move || v2.upsert_checked(&cookie, user_id, &n, &d, robux, &g)).await {
                    Ok((_, updated)) => results.push(json!({"index": index, "ok": true, "user_id": user_id, "name": name,
                        "display_name": display_name, "updated": updated})),
                    Err(e) => results.push(json!({"index": index, "ok": false, "error": e})),
                }
            }
            Err(e) if e == "signed-out" => results.push(json!({"index": index, "ok": false, "error": "Roblox says this sign-in has expired"})),
            Err(e) => results.push(json!({"index": index, "ok": false, "error": e})),
        }
    }
    changed(s);
    Ok(Value::Array(results))
}

async fn page_info(app: &Arc<App>, s: &Arc<Session>, ids: Vec<String>) -> Res<Value> {
    let v = s.owner.clone().ok_or("no vault")?;
    let ids2 = ids.clone();
    let (views, cookie) = blocking(move || {
        let views = v.views_by_ids(&ids2)?;
        let cookie = v.any_valid_cookie(Some(&ids2));
        Ok((views, cookie))
    })
    .await?;
    let user_ids: Vec<u64> = views.iter().map(|a| a.user_id).filter(|u| *u > 0).collect();
    let rbx = app.rbx.clone();
    // Headshots are public (cached, may use the proxy); presence goes direct
    // with one of the page's own valid cookies, one request per 100 users.
    let (avatars, presences) = tokio::join!(rbx.headshots(&user_ids), async {
        match &cookie {
            Some(c) => rbx.presence(c, &user_ids).await,
            None => Vec::new(),
        }
    });
    let presence: HashMap<String, Value> = presences.into_iter().map(|p| (p.user_id.to_string(), json!(p))).collect();
    let avatars: HashMap<String, String> = avatars.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
    Ok(json!({"avatars": avatars, "presence": presence}))
}

fn owner_of(app: &App, headers: &HeaderMap, query: &HashMap<String, String>) -> Result<(Arc<Session>, Arc<OwnerVault>), Response> {
    let id = headers.get("x-rove-session").and_then(|v| v.to_str().ok()).map(str::to_owned).or_else(|| query.get("session").cloned());
    let session = id.and_then(|id| app.sessions.lock().unwrap().get(&id).cloned());
    match session {
        Some(s) => match s.owner.clone() {
            Some(v) => Ok((s, v)),
            None => Err(fail(StatusCode::NOT_FOUND, "Not available here")),
        },
        None => Err(fail(StatusCode::UNAUTHORIZED, "session-expired")),
    }
}

/// POST /api/vault/import?job=&offset=&total=&last=1&group= : one chunk of
/// an uploaded file (any size, sent in pieces of a few MB). Lines: a cookie,
/// or `user:pass:cookie`, `user_id:cookie` and similar.
pub async fn import(AxState(app): AxState<Arc<App>>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>, body: axum::body::Bytes) -> Response {
    let (s, v) = match owner_of(&app, &headers, &q) {
        Ok(x) => x,
        Err(r) => return r,
    };
    s.touch();
    let job: String = q.get("job").cloned().unwrap_or_default().chars().filter(|c| c.is_ascii_alphanumeric()).take(40).collect();
    if job.is_empty() {
        return fail(StatusCode::BAD_REQUEST, "Missing job");
    }
    let num = |k: &str| q.get(k).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    let (offset, total, last) = (num("offset"), num("total"), q.get("last").is_some_and(|v| v == "1"));
    let group = q.get("group").cloned().unwrap_or_default();
    let labels = util::read_json(&s.profile.join("accounts.json"));
    let job2 = job.clone();
    let result = tokio::task::spawn_blocking(move || v.import_chunk(&job2, offset, total, last, &group, &body, labels.as_ref())).await;
    match result {
        Ok(Ok(progress)) => {
            s.emit("rove://vault-import", progress.clone());
            if progress["done"] == true {
                changed(&s);
            }
            ok(progress)
        }
        Ok(Err(e)) => fail(StatusCode::OK, e),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, format!("import failed: {e}")),
    }
}

/// GET /api/vault/export?session= : every account as `user_id:username:cookie`
/// lines (the owner's own data), streamed so a million rows never sit in memory.
pub async fn export(AxState(app): AxState<Arc<App>>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Response {
    let (s, v) = match owner_of(&app, &headers, &q) {
        Ok(x) => x,
        Err(r) => return r,
    };
    s.touch();
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<axum::body::Bytes, std::io::Error>>(4);
    tokio::task::spawn_blocking(move || {
        let head = format!("# Rove vault export, {} UTC ms. Lines: user_id:username:cookie. Keep this file private.\n", util::now_ms());
        if tx.blocking_send(Ok(head.into())).is_err() {
            return;
        }
        let mut after = 0i64;
        loop {
            match v.export_batch(after, 5000) {
                Ok((last, text)) => {
                    if last == after {
                        break;
                    }
                    after = last;
                    if tx.blocking_send(Ok(text.into())).is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let _ = tx.blocking_send(Err(std::io::Error::other(e)));
                    break;
                }
            }
        }
    });
    let stream = futures::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|item| (item, rx)) });
    (
        [
            (axum::http::header::CONTENT_TYPE, "text/plain; charset=utf-8".to_owned()),
            (axum::http::header::CONTENT_DISPOSITION, "attachment; filename=\"rove-accounts.txt\"".to_owned()),
            (axum::http::header::CACHE_CONTROL, "no-store".to_owned()),
        ],
        axum::body::Body::from_stream(stream),
    )
        .into_response()
}
