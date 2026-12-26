use super::*;

#[cfg(feature = "rust-host")]
#[test]
fn badge_reads_do_not_queue_behind_asset_delivery() {
    let (session, _) = crate::allocation::scripted_session(vec![(200, r#"{"data":[]}"#.into())]);
    let assets = AnimationAssetBackend::authenticated(None, session);
    std::thread::scope(|scope| {
        let guard = assets.delivery.lock().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let backend = &assets;
        scope.spawn(move || {
            let _ = tx.send(backend.badge_awards(19, &[7]));
        });
        let response = rx.recv_timeout(Duration::from_secs(2));
        drop(guard);
        assert_eq!(response.unwrap().unwrap(), json!({"data":[]}));
    });
}

#[test]
fn references_normalize_only_roblox_asset_ids() {
    for reference in [
        "rbxassetid://00123",
        "http://www.roblox.com/asset/?id=123",
        "https://roblox.com/asset?id=123",
        "http://www.roblox.com/Asset?ID=123",
        "http://www.roblox.com/ASSET/?Id=123",
        // Spaces around the digits, as a real 0.751 client takes them (Grow a Garden's
        // Goblin pet animations end in one).
        "rbxassetid://123 ",
        "rbxassetid:// 00123",
        "rbxassetid://  123  ",
        "https://roblox.com/asset?id=123%20",
    ] {
        assert_eq!(
            Reference::parse(reference).unwrap().canonical(),
            "rbxassetid://123"
        );
    }
    for reference in [
        "rbxassetid://0",
        "rbxassetid://-1",
        "https://roblox.com.evil.test/asset?id=123",
        "https://roblox.com/asset?id=1&id=2",
        "https://name@roblox.com/asset?id=1",
        "https://roblox.com:444/asset?id=1",
        "https://roblox.com/asset?id=1#fragment",
        "file:///clip",
        "123",
        "active://other-vm",
        "rbxassetid:// ",
        "rbxassetid://1 2",
        "rbxassetid://12a",
    ] {
        assert!(Reference::parse(reference).is_err(), "{reference}");
    }
}

#[test]
fn local_paths_reject_traversal_and_windows_device_syntax() {
    for reference in [
        "rbxasset:///tmp/a",
        "rbxasset://../a",
        "rbxasset://a/../b",
        "rbxasset://a//b",
        "rbxasset://a\\b",
        "rbxasset://C:/file",
        "rbxasset://file:stream",
        "rbxasset://%2e%2e/file",
        "rbxasset://a?b",
    ] {
        assert_eq!(Reference::parse(reference), Err(AssetError::InvalidPath));
    }
    assert_eq!(
        Reference::parse("rbxasset://animations/walk.rbxm")
            .unwrap()
            .canonical(),
        "rbxasset://animations/walk.rbxm"
    );
}

#[test]
fn delivery_urls_never_accept_an_unrelated_host_or_credentials() {
    assert!(cdn_url("https://contentdelivery.roblox.com/v1/asset/opaque-signed-reference").is_ok());
    assert!(cdn_url("https://subdomain.contentdelivery.roblox.com/file").is_err());
    let url = "https://c0.rbxcdn.com/animation?token=not-a-real-secret";
    assert_eq!(
        delivery_location(&json!({"locations":[{"location":url}]})).unwrap(),
        url
    );
    // `/v1/assets/batch` answers a single `location`.
    assert_eq!(delivery_location(&json!({"location":url,"requestId":"1"})).unwrap(), url);
    assert_eq!(
        delivery_location(&json!({"location":"https://evil.example/file"})),
        Err(AssetError::InvalidRedirect)
    );
    for url in [
        "http://c0.rbxcdn.com/file",
        "https://rbxcdn.com.evil.test/file",
        "https://user:password@c0.rbxcdn.com/file",
        "https://c0.rbxcdn.com:444/file",
        "https://127.0.0.1/file",
        "https://roblox.com/file",
        "file:///tmp/file",
    ] {
        assert_eq!(cdn_url(url), Err(AssetError::InvalidRedirect));
    }
    for data in [
        json!({}),
        json!({"locations":[]}),
        json!({"locations":[{"location":url}],"errors":[{"message":"denied"}]}),
    ] {
        assert_eq!(delivery_location(&data), Err(AssetError::InvalidDelivery));
    }
}

#[test]
fn offline_backend_decodes_real_xml_and_reports_missing_authentication() {
    let backend = AnimationAssetBackend::local(Some(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../tests/fixtures"),
    ));
    let clip = backend
        .load("rbxasset://animations/two-keyframes.rbxmx")
        .unwrap();
    assert_eq!(clip["length"], 2.0);
    // Pose rows travel packed; expanded they are the plain clip, whose
    // encoded length the clip records for the size limits.
    let mut plain = animation_codec::packed::expand(&clip).unwrap();
    let recorded = plain.as_object_mut().unwrap().remove(PLAIN_LEN).unwrap();
    assert_eq!(recorded, json!(crate::json_bounds::encoded_len(&plain)));
    assert_eq!(plain_json_len(&clip, true), crate::json_bounds::encoded_len(&plain));
    assert_eq!(
        plain["keyframes"][1]["poses"][1]["position"],
        json!([4.0, 0.0, 0.0])
    );
    assert_eq!(clip["source_sha256"].as_str().unwrap().len(), 64);
    assert_eq!(
        backend.load("rbxassetid://123"),
        Err(AssetError::AuthenticationRequired)
    );
    assert_eq!(
        backend.load("rbxasset://animations/missing.rbxm"),
        Err(AssetError::LocalUnavailable)
    );
}

#[test]
fn bounded_reads_reject_empty_and_oversized_assets() {
    assert_eq!(read_bounded(&[][..]), Err(AssetError::TooLarge));
    assert_eq!(
        read_bounded(std::io::repeat(0).take((MAX_BYTES + 1) as u64)),
        Err(AssetError::TooLarge)
    );
}

#[cfg(unix)]
#[test]
fn local_symlinks_cannot_escape_the_content_root() {
    let base = std::env::temp_dir().join(format!("rove-animation-symlink-{}", std::process::id()));
    fs::create_dir_all(base.join("content")).unwrap();
    fs::write(base.join("outside"), b"not an animation").unwrap();
    std::os::unix::fs::symlink(base.join("outside"), base.join("content/clip")).unwrap();
    let result = AnimationAssetBackend::local(Some(base.join("content"))).load("rbxasset://clip");
    fs::remove_dir_all(base).unwrap();
    assert_eq!(result, Err(AssetError::InvalidPath));
}

#[test]
fn authenticated_downloads_ask_v1_batch_with_the_place() {
    let (session, log) = crate::allocation::scripted_session(vec![
        (429, "{}".into()),
        (200, json!([{"errors":[{"code":403,"message":"User is not authorized to access Asset."}],"requestId":"0"}]).to_string()),
    ]);
    let backend = AnimationAssetBackend::authenticated(None, session.with_asset_place(1818));
    assert_eq!(backend.download(507_771_019), Err(AssetError::InvalidDelivery));
    let log = log.lock().unwrap();
    assert_eq!(log.len(), 2, "a 429 is retried");
    let (method, path, headers, body) = &log[1];
    assert_eq!((method.as_str(), path.as_str()), ("POST", "/v1/assets/batch"));
    assert!(headers.iter().any(|(k, v)| k == "Roblox-Place-Id" && v == "1818"));
    let body: Value = serde_json::from_slice(body.as_ref().unwrap()).unwrap();
    assert_eq!(body, json!([{"assetId": 507_771_019u64, "requestId": "0"}]));
}

// A model keeps its id when its owner publishes a new version: Rayfield's
// interface does, and its script warns "Build Mismatch" on any other build.
// So a script's GetObjects reads what Roblox delivers now, while animations
// and sounds keep their cached file.
#[test]
fn current_content_bytes_asks_delivery_past_a_cached_copy() {
    let dir = std::env::temp_dir().join(format!("rove-asset-cache-current-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("10804731440.rbxm"), b"<roblox!an older build").unwrap();
    TEST_CACHE_DIR.with(|slot| *slot.borrow_mut() = Some(dir.clone()));
    let (session, log) = crate::allocation::scripted_session(vec![(
        200,
        json!([{"errors":[{"code":403,"message":"User is not authorized to access Asset."}],"requestId":"0"}]).to_string(),
    )]);
    let backend = AnimationAssetBackend::authenticated(None, session);
    let cached = backend.content_bytes("rbxassetid://10804731440");
    let asked_for_cached = log.lock().unwrap().len();
    let current = backend.current_content_bytes("rbxassetid://10804731440");
    let asked_for_current = log.lock().unwrap().len();
    TEST_CACHE_DIR.with(|slot| *slot.borrow_mut() = None);
    fs::remove_dir_all(dir).unwrap();
    assert_eq!(cached.as_deref(), Ok(&b"<roblox!an older build"[..]));
    assert_eq!(asked_for_cached, 0, "the cached read asks nothing");
    assert_eq!(current, Err(AssetError::InvalidDelivery), "delivery's answer, not the cached file");
    assert_eq!(asked_for_current, 1, "one delivery request");
    let log = log.lock().unwrap();
    assert_eq!((log[0].0.as_str(), log[0].1.as_str()), ("POST", "/v1/assets/batch"));
    // A file of the content folder has no delivery to ask.
    assert_eq!(
        AnimationAssetBackend::local(None).current_content_bytes("rbxasset://models/missing.rbxm"),
        Err(AssetError::LocalUnavailable)
    );
}

/// A CDN download carries the real client's User-Agent with the live version,
/// and otherwise the request it sent before: no cookie, Accept: */* in ureq's
/// own place, Accept-Encoding: identity.
#[test]
fn cdn_requests_send_the_real_client_user_agent() {
    use crate::client_version::wire;
    let _turn = crate::client_version::seeding_turn();
    crate::client_version::seed("0.751.0.7511587");
    let backend = AnimationAssetBackend::local(None);
    let (base, read) = wire::serve_one("200 OK", "{}");
    let response = backend.cdn_request(&format!("{base}/v1/asset"), Duration::from_secs(5)).call().unwrap();
    assert_eq!(response.status(), 200);
    let request = read.join().unwrap();
    assert_eq!(request.line, "GET /v1/asset HTTP/1.1");
    assert_eq!(
        wire::lines(&request),
        [
            format!("Host: {}", base.trim_start_matches("http://")).as_str(),
            "User-Agent: Roblox/DarwinRobloxApp/0.751.0.7511587 (GlobalDist; RobloxDirectDownload)",
            "Accept: */*",
            "Accept-Encoding: identity",
        ]
    );
}
