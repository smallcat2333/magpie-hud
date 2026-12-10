use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use http_body_util::BodyExt;
use magpie_hud_server::{
    auth::{random_secret, KeyDatabase},
    router, App, ServerConfig,
};
use serde_json::Value;
use std::time::Duration;
use tower::ServiceExt;

#[tokio::test]
async fn authentication_origin_and_sse_revocation_work_end_to_end() {
    let directory = std::env::temp_dir().join(format!("hud-http-{}", random_secret()));
    std::fs::create_dir_all(&directory).unwrap();
    let log = directory.join("usage.jsonl");
    let private_error = "private upstream diagnostic payload";
    let row = serde_json::json!({"t":chrono::Local::now().to_rfc3339(),"session":"failed-session","providerAccount":"test@example.test","agent":"claude","model":"group/test","status":400,"err":private_error});
    std::fs::write(&log, format!("{row}\n")).unwrap();

    let reservation = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let magpie_host = reservation.local_addr().unwrap().to_string();
    drop(reservation);
    let mut db = KeyDatabase::default();
    let (key_id, key) = db.create("integration".into());
    db.save(&directory).unwrap();
    let app = App::start(ServerConfig {
        data_dir: directory.clone(),
        usage_jsonl_path: log,
        magpie_host,
        ..ServerConfig::default()
    })
    .unwrap();
    let api = router(app.clone());
    let response = api
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/snapshot")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let response = api
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/login")
                .header("host", "127.0.0.1:3435")
                .header("origin", "https://attacker.invalid")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::json!({"key":key}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let response = api
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/login")
                .header("host", "127.0.0.1:3435")
                .header("origin", "http://127.0.0.1:3435")
                .header("content-type", "application/json")
                .body(Body::from(serde_json::json!({"key":key}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let set_cookie = response.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .to_owned();
    assert!(set_cookie.contains("HttpOnly") && set_cookie.contains("SameSite=Strict"));
    assert!(!set_cookie.contains(&key));
    let cookie = set_cookie.split(';').next().unwrap();
    let response = api
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/snapshot")
                .header("cookie", cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let snapshot: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(snapshot["instanceId"].as_str().is_some());
    assert!(snapshot["snapshot"].is_object());
    assert!(!String::from_utf8_lossy(&bytes).contains(directory.to_string_lossy().as_ref()));
    assert!(
        !String::from_utf8_lossy(&bytes).contains(private_error),
        "provider errors must not leak through repeated note text"
    );
    let response = api
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/query/not_a_command")
                .header("authorization", format!("Bearer {key}"))
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let response = api
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/events")
                .header("cookie", cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    let first = tokio::time::timeout(Duration::from_secs(2), body.frame())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .into_data()
        .unwrap();
    assert!(String::from_utf8_lossy(&first).contains("event: snapshot"));
    db.keys.remove(&key_id);
    db.save(&directory).unwrap();
    let frame = tokio::time::timeout(Duration::from_secs(3), body.frame())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .into_data()
        .unwrap();
    assert!(String::from_utf8_lossy(&frame).contains("auth-expired"));
    let response = api
        .oneshot(
            Request::builder()
                .uri("/api/v1/snapshot")
                .header("cookie", cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let service = app.service.clone();
    tokio::task::spawn_blocking(move || service.stop())
        .await
        .unwrap();
    std::fs::remove_dir_all(directory).unwrap();
}

fn parse_sse_data(chunk: &[u8]) -> Value {
    let text = String::from_utf8_lossy(chunk);
    let data = text
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(str::trim)
        .collect::<Vec<_>>()
        .join("\n");
    serde_json::from_str(&data).expect("SSE frame must contain JSON data")
}

#[tokio::test]
async fn static_asset_caching_etag_304_and_gzip_work() {
    let directory = std::env::temp_dir().join(format!("hud-static-{}", random_secret()));
    std::fs::create_dir_all(&directory).unwrap();
    let log = directory.join("usage.jsonl");
    std::fs::write(&log, "").unwrap();

    let reservation = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let magpie_host = reservation.local_addr().unwrap().to_string();
    drop(reservation);

    let mut db = KeyDatabase::default();
    let (_, key) = db.create("static-test".into());
    db.save(&directory).unwrap();

    let app = App::start(ServerConfig {
        data_dir: directory.clone(),
        usage_jsonl_path: log,
        magpie_host,
        ..ServerConfig::default()
    })
    .unwrap();
    let api = router(app.clone());

    // 1. Versioned static asset with gzip
    let gzip_res = api
        .clone()
        .oneshot(
            Request::builder()
                .uri("/hud.js?v=1.0.43")
                .header("accept-encoding", "gzip, deflate, br")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(gzip_res.status(), StatusCode::OK);
    assert_eq!(
        gzip_res.headers()["cache-control"].to_str().unwrap(),
        "public, max-age=31536000, immutable"
    );
    assert_eq!(
        gzip_res.headers()["content-encoding"].to_str().unwrap(),
        "gzip"
    );
    assert_eq!(
        gzip_res.headers()["vary"].to_str().unwrap(),
        "Accept-Encoding"
    );
    let etag = gzip_res.headers()["etag"].to_str().unwrap().to_owned();
    assert!(etag.starts_with('"') && etag.ends_with('"'));
    let gzip_bytes = gzip_res.into_body().collect().await.unwrap().to_bytes();

    let mut decoder = flate2::read::GzDecoder::new(&gzip_bytes[..]);
    let mut decoded = Vec::new();
    std::io::Read::read_to_end(&mut decoder, &mut decoded).unwrap();
    assert!(!decoded.is_empty());

    // Uncompressed response should match decompressed gzip body
    let raw_res = api
        .clone()
        .oneshot(
            Request::builder()
                .uri("/hud.js?v=1.0.43")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(raw_res.status(), StatusCode::OK);
    assert!(raw_res.headers().get("content-encoding").is_none());
    let raw_bytes = raw_res.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(decoded, raw_bytes.as_ref());

    // 2. Conditional 304 Not Modified (exact and W/ comma-separated list)
    for inm in [etag.as_str(), &format!("\"other\", W/{etag}")] {
        let not_mod = api
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/hud.js?v=1.0.43")
                    .header("if-none-match", inm)
                    .header("accept-encoding", "gzip")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(not_mod.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(not_mod.headers()["etag"].to_str().unwrap(), etag);
        assert_eq!(
            not_mod.headers()["cache-control"].to_str().unwrap(),
            "public, max-age=31536000, immutable"
        );
        assert_eq!(
            not_mod.headers()["vary"].to_str().unwrap(),
            "Accept-Encoding"
        );
        let empty = not_mod.into_body().collect().await.unwrap().to_bytes();
        assert!(empty.is_empty());
    }

    // 3. Unversioned non-HTML static asset uses 1h must-revalidate
    let unversioned = api
        .clone()
        .oneshot(
            Request::builder()
                .uri("/hud.js")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unversioned.status(), StatusCode::OK);
    assert_eq!(
        unversioned.headers()["cache-control"].to_str().unwrap(),
        "public, max-age=3600, must-revalidate"
    );

    // 4. HTML index.html and /api/v1/snapshot must stay no-store
    for uri in ["/", "/index.html?v=1.0.43"] {
        let html_res = api
            .clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(html_res.status(), StatusCode::OK);
        assert_eq!(
            html_res.headers()["cache-control"].to_str().unwrap(),
            "no-store"
        );
        assert!(html_res.headers().get("etag").is_some());
    }

    let snap_res = api
        .oneshot(
            Request::builder()
                .uri("/api/v1/snapshot")
                .header("authorization", format!("Bearer {key}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(snap_res.status(), StatusCode::OK);
    assert_eq!(
        snap_res.headers()["cache-control"].to_str().unwrap(),
        "no-store"
    );
    assert_eq!(
        snap_res.headers()["content-type"].to_str().unwrap(),
        "application/json"
    );

    let service = app.service.clone();
    tokio::task::spawn_blocking(move || service.stop())
        .await
        .unwrap();
    std::fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn sse_initial_frame_is_full_and_unchanged_ledger_emits_delta() {
    let directory = std::env::temp_dir().join(format!("hud-sse-delta-{}", random_secret()));
    std::fs::create_dir_all(&directory).unwrap();
    let log = directory.join("usage.jsonl");
    let row = serde_json::json!({
        "t": chrono::Local::now().to_rfc3339(),
        "session": "delta-session",
        "providerAccount": "acct@example.test",
        "agent": "claude",
        "model": "claude-sonnet-4",
        "status": 200,
        "in": 120,
        "out": 40
    });
    std::fs::write(&log, format!("{row}\n")).unwrap();

    let reservation = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let magpie_host = reservation.local_addr().unwrap().to_string();
    drop(reservation);

    let mut db = KeyDatabase::default();
    let (_, key) = db.create("sse-delta".into());
    db.save(&directory).unwrap();

    let app = App::start(ServerConfig {
        data_dir: directory.clone(),
        usage_jsonl_path: log,
        magpie_host,
        ..ServerConfig::default()
    })
    .unwrap();
    let api = router(app.clone());

    let response = api
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/events")
                .header("authorization", format!("Bearer {key}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();

    // Initial SSE frame must be full (no ledgerUnchanged, includes modelUsage)
    let first = tokio::time::timeout(Duration::from_secs(2), body.frame())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .into_data()
        .unwrap();
    let first_json = parse_sse_data(&first);
    assert!(first_json["snapshot"].get("ledgerUnchanged").is_none());
    assert!(first_json["snapshot"].get("modelUsage").is_some());
    assert!(first_json["snapshot"].get("recentRequests").is_some());
    assert!(first_json["snapshot"].get("callerKeyNames").is_some());
    assert!(first_json["snapshot"].get("daily").is_some());
    assert!(first_json["snapshot"].get("agentStats").is_some());

    // Publish an update with bumped revision but unchanged ledger heavy fields
    let mut next = app.service.snapshot();
    next.revision += 1;
    app.publish_snapshot(&next);

    let second = tokio::time::timeout(Duration::from_secs(2), body.frame())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .into_data()
        .unwrap();
    let second_json = parse_sse_data(&second);
    assert_eq!(second_json["revision"].as_u64(), Some(next.revision));
    assert_eq!(
        second_json["snapshot"]["ledgerUnchanged"].as_bool(),
        Some(true)
    );
    assert!(second_json["snapshot"].get("modelUsage").is_none());
    assert!(second_json["snapshot"].get("recentRequests").is_none());
    assert!(second_json["snapshot"].get("callerKeyNames").is_none());
    assert!(second_json["snapshot"].get("modelPrices").is_none());
    assert!(second_json["snapshot"].get("daily").is_some());
    assert!(second_json["snapshot"].get("agentStats").is_some());

    // /api/v1/snapshot must still serve the full snapshot
    let snap_res = api
        .oneshot(
            Request::builder()
                .uri("/api/v1/snapshot")
                .header("authorization", format!("Bearer {key}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(snap_res.status(), StatusCode::OK);
    let snap_bytes = snap_res.into_body().collect().await.unwrap().to_bytes();
    let snap_json: Value = serde_json::from_slice(&snap_bytes).unwrap();
    assert_eq!(snap_json["revision"].as_u64(), Some(next.revision));
    assert!(snap_json["snapshot"].get("ledgerUnchanged").is_none());
    assert!(snap_json["snapshot"].get("modelUsage").is_some());

    // Publish a ledger change -> SSE must emit a full frame again
    next.revision += 1;
    next.ledger_revision += 1;
    app.publish_snapshot(&next);

    let third = tokio::time::timeout(Duration::from_secs(2), body.frame())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .into_data()
        .unwrap();
    let third_json = parse_sse_data(&third);
    assert_eq!(third_json["revision"].as_u64(), Some(next.revision));
    assert!(third_json["snapshot"].get("ledgerUnchanged").is_none());
    assert!(third_json["snapshot"].get("modelUsage").is_some());

    let service = app.service.clone();
    tokio::task::spawn_blocking(move || service.stop())
        .await
        .unwrap();
    std::fs::remove_dir_all(directory).unwrap();
}
