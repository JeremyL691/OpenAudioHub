//! Single-account mode: page visits sign in the one local account, and sign-up stays closed.

use axum::body::{Body, to_bytes};
use axum::http::{HeaderValue, Request, StatusCode, header};
use oah::{AppState, Config, db};
use serde_json::Value;
use tower::ServiceExt;

const LOCAL_HOST: &str = "localhost:3000";

async fn app(multi_user: bool) -> (axum::Router, AppState) {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::for_tests(dir.path());
    config.multi_user = multi_user;
    let state = AppState::new(config, db::open_memory().await.unwrap());
    (oah::app(state.clone()), state)
}

fn page(path: &str, host: &str) -> Request<Body> {
    Request::get(path)
        .header(header::HOST, host)
        .body(Body::empty())
        .unwrap()
}

fn location(res: &axum::response::Response) -> &str {
    res.headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
}

fn session_pair(res: &axum::response::Response) -> String {
    let cookie = res
        .headers()
        .get(header::SET_COOKIE)
        .expect("a session cookie")
        .to_str()
        .unwrap();
    assert!(cookie.starts_with("oah_session="));
    cookie.split(';').next().unwrap().to_owned()
}

async fn json(res: axum::response::Response) -> Value {
    let body = to_bytes(res.into_body(), 1024 * 1024).await.unwrap();
    serde_json::from_slice(&body).unwrap()
}

#[tokio::test]
async fn anonymous_root_signs_in_and_opens_the_dashboard() {
    let (app, _) = app(false).await;
    let res = app.oneshot(page("/", LOCAL_HOST)).await.unwrap();
    assert_eq!(res.status(), StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(location(&res), "/dashboard");
    session_pair(&res);
}

#[tokio::test]
async fn anonymous_login_and_register_pages_sign_in() {
    let (app, _) = app(false).await;
    for path in ["/login", "/register"] {
        let res = app.clone().oneshot(page(path, LOCAL_HOST)).await.unwrap();
        assert_eq!(res.status(), StatusCode::TEMPORARY_REDIRECT, "{path}");
        assert_eq!(location(&res), "/dashboard", "{path}");
        session_pair(&res);
    }
}

#[tokio::test]
async fn anonymous_app_page_keeps_its_path_and_query() {
    let (app, _) = app(false).await;
    let res = app
        .oneshot(page("/recordings?q=x", LOCAL_HOST))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(location(&res), "/recordings?q=x");
    session_pair(&res);
}

#[tokio::test]
async fn every_visit_gets_a_session_for_the_same_local_user() {
    let (app, _) = app(false).await;
    let mut user_ids = Vec::new();
    for _ in 0..2 {
        let res = app.clone().oneshot(page("/", LOCAL_HOST)).await.unwrap();
        let cookie = session_pair(&res);
        let req = Request::get("/api/auth/get-session")
            .header(header::HOST, LOCAL_HOST)
            .header(header::COOKIE, HeaderValue::from_str(&cookie).unwrap())
            .body(Body::empty())
            .unwrap();
        let body = json(app.clone().oneshot(req).await.unwrap()).await;
        assert_eq!(body["user"]["email"], "local@openaudiohub.localhost");
        user_ids.push(body["user"]["id"].as_str().unwrap().to_owned());
    }
    assert_eq!(user_ids[0], user_ids[1]);
}

#[tokio::test]
async fn unknown_host_is_sent_to_the_app_url_without_a_session() {
    let (app, _) = app(false).await;
    let res = app.oneshot(page("/", "evil.example:3000")).await.unwrap();
    assert_eq!(res.status(), StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(location(&res), "http://localhost:3000/dashboard");
    assert!(res.headers().get(header::SET_COOKIE).is_none());
}

#[tokio::test]
async fn forwarded_host_counts_as_the_app_host() {
    let (app, _) = app(false).await;
    let req = Request::get("/")
        .header(header::HOST, "internal:8080")
        .header("x-forwarded-host", LOCAL_HOST)
        .body(Body::empty())
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(location(&res), "/dashboard");
    session_pair(&res);
}

#[tokio::test]
async fn sign_up_is_refused_in_single_account_mode() {
    let (app, _) = app(false).await;
    let req = Request::post("/api/auth/sign-up/email")
        .header(header::HOST, LOCAL_HOST)
        .header(header::ORIGIN, "http://localhost:3000")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            r#"{"email":"owner@example.test","password":"long-enough-password","name":"Owner"}"#,
        ))
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    let body = json(res).await;
    assert_eq!(body["code"], "REGISTRATION_DISABLED");
}

#[tokio::test]
async fn config_reports_single_account_with_registration_closed() {
    let (app, _) = app(false).await;
    let res = app
        .oneshot(page("/api/auth/config", LOCAL_HOST))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = json(res).await;
    assert_eq!(body["singleAccount"], true);
    assert_eq!(body["registrationEnabled"], false);
}

#[tokio::test]
async fn api_routes_do_not_sign_in_automatically() {
    let (app, _) = app(false).await;
    let res = app
        .oneshot(page("/api/recordings", LOCAL_HOST))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    assert!(res.headers().get(header::SET_COOKIE).is_none());
}

#[tokio::test]
async fn multi_user_mode_does_not_sign_in_anonymous_visitors() {
    let (app, _) = app(true).await;
    let res = app.clone().oneshot(page("/", LOCAL_HOST)).await.unwrap();
    assert_ne!(res.status(), StatusCode::TEMPORARY_REDIRECT);
    assert!(res.headers().get(header::SET_COOKIE).is_none());

    let res = app
        .oneshot(page("/api/auth/config", LOCAL_HOST))
        .await
        .unwrap();
    let body = json(res).await;
    assert_eq!(body["singleAccount"], false);
}

#[tokio::test]
async fn provider_security_keyless_policy_chat_default_and_merge_eligibility() {
    let dir = tempfile::tempdir().unwrap();
    let local_dir = dir.path().join("local-rec");
    let export_dir = dir.path().join("auto-export");
    std::fs::create_dir_all(&local_dir).unwrap();
    std::fs::create_dir_all(&export_dir).unwrap();

    let mut config = Config::for_tests(dir.path());
    config.multi_user = false;
    config.desktop = Some(oah::config::Desktop {
        launch_secret: "0123456789abcdef0123456789abcdef-launch".into(),
        user_id: None,
    });
    let state = AppState::new(config, db::open_memory().await.unwrap());
    let app = oah::app(state.clone());

    let sign_in = app
        .clone()
        .oneshot(
            Request::post("/api/desktop/session")
                .header(header::HOST, LOCAL_HOST)
                .header(
                    header::AUTHORIZATION,
                    "Bearer 0123456789abcdef0123456789abcdef-launch",
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let cookie = session_pair(&sign_in);

    let authed_json = |method: &str, path: &str, body: serde_json::Value| {
        Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, LOCAL_HOST)
            .header(header::ORIGIN, "http://localhost:3000")
            .header(header::COOKIE, HeaderValue::from_str(&cookie).unwrap())
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    };

    // 1. Single-account / desktop allows keyless localhost Ollama.
    let res = app
        .clone()
        .oneshot(authed_json(
            "POST",
            "/api/settings/ai/providers",
            serde_json::json!({
                "provider": "Ollama",
                "baseUrl": "http://127.0.0.1:11434/v1",
                "defaultModel": "llama3",
                "isDefaultEnhancement": false
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let ollama_id = json(res).await["provider"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // 2. Updating keyless localhost Ollama to a remote URL without supplying a key is refused.
    let bad_update = app
        .clone()
        .oneshot(authed_json(
            "PUT",
            &format!("/api/settings/ai/providers/{ollama_id}"),
            serde_json::json!({
                "baseUrl": "https://remote.example.com/v1",
                "defaultModel": "llama3"
            }),
        ))
        .await
        .unwrap();
    assert_eq!(bad_update.status(), StatusCode::BAD_REQUEST);
    assert_eq!(json(bad_update).await["code"], "MISSING_REQUIRED_FIELD");

    // 3. Custom without baseUrl is refused.
    let bad_custom = app
        .clone()
        .oneshot(authed_json(
            "POST",
            "/api/settings/ai/providers",
            serde_json::json!({
                "provider": "Custom",
                "apiKey": "sk-test"
            }),
        ))
        .await
        .unwrap();
    assert_eq!(bad_custom.status(), StatusCode::BAD_REQUEST);
    assert_eq!(json(bad_custom).await["code"], "INVALID_INPUT");

    // 4. Add a second provider as default enhancement and verify GET /chat reports its providerId.
    let res_b = app
        .clone()
        .oneshot(authed_json(
            "POST",
            "/api/settings/ai/providers",
            serde_json::json!({
                "provider": "OpenAI",
                "apiKey": "sk-openai-test",
                "defaultModel": "gpt-4o-mini",
                "isDefaultEnhancement": true
            }),
        ))
        .await
        .unwrap();
    assert_eq!(res_b.status(), StatusCode::OK);
    let openai_id = json(res_b).await["provider"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let session_req = Request::get("/api/auth/get-session")
        .header(header::HOST, LOCAL_HOST)
        .header(header::COOKIE, HeaderValue::from_str(&cookie).unwrap())
        .body(Body::empty())
        .unwrap();
    let user_id = json(app.clone().oneshot(session_req).await.unwrap()).await["user"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Seed two real audio recordings and verify manual merge keeps auto_export_eligible = 1 when
    // localStorageFolder != autoExportFolder, and sets 0 when they are the same directory with ogg.
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../contract-tests/fixtures/tone-3s.mp3");
    let rec_dir = state.config.storage_root.join(&user_id);
    std::fs::create_dir_all(&rec_dir).unwrap();
    for id in ["m1", "m2"] {
        let key = format!("{user_id}/{id}.mp3");
        std::fs::copy(&fixture, state.config.storage_root.join(&key)).unwrap();
        sqlx::query(
            "INSERT INTO recordings (id, user_id, device_sn, plaud_file_id, filename, duration, start_time, end_time, \
             filesize, file_md5, storage_type, storage_path, downloaded_at, plaud_version, is_trash, created_at, updated_at, title_source, auto_export_eligible) \
             VALUES (?, ?, 'local', ?, ?, 3000, 1000, 4000, 100, 'md5', 'local', ?, 1, '1', 0, 1, 1, 'original', 0)",
        )
        .bind(id)
        .bind(&user_id)
        .bind(id)
        .bind(state.config.field_key.encrypt("Clip"))
        .bind(&key)
        .execute(&state.db)
        .await
        .unwrap();
    }

    // Check GET /api/recordings/m1/chat resolves the default enhancement provider (OpenAI, not Ollama).
    let chat_get = app
        .clone()
        .oneshot(
            Request::get("/api/recordings/m1/chat")
                .header(header::HOST, LOCAL_HOST)
                .header(header::COOKIE, HeaderValue::from_str(&cookie).unwrap())
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(chat_get.status(), StatusCode::OK);
    let chat_body = json(chat_get).await;
    assert_eq!(chat_body["preference"]["providerId"], openai_id);
    assert_eq!(chat_body["preference"]["provider"], "OpenAI");

    // Case A: localStorageFolder (A) != autoExportFolder (B) => merged recording stays eligible.
    sqlx::query(
        "INSERT INTO user_settings (user_id, data, updated_at) VALUES (?, ?, 1) \
         ON CONFLICT(user_id) DO UPDATE SET data = excluded.data",
    )
    .bind(&user_id)
    .bind(
        serde_json::json!({
            "localStorageFolder": local_dir.to_string_lossy(),
            "autoExport": true,
            "autoExportFolder": export_dir.to_string_lossy(),
            "autoExportFormat": "ogg"
        })
        .to_string(),
    )
    .execute(&state.db)
    .await
    .unwrap();

    let merge_diff = app
        .clone()
        .oneshot(authed_json(
            "POST",
            "/api/recordings/merge",
            serde_json::json!({ "ids": ["m1", "m2"], "title": "Cross Dir Merge" }),
        ))
        .await
        .unwrap();
    assert_eq!(merge_diff.status(), StatusCode::CREATED);
    let merged_diff_id = json(merge_diff).await["id"].as_str().unwrap().to_owned();
    let eligible_diff: i64 =
        sqlx::query_scalar("SELECT auto_export_eligible FROM recordings WHERE id = ?")
            .bind(&merged_diff_id)
            .fetch_one(&state.db)
            .await
            .unwrap();
    assert_eq!(
        eligible_diff, 1,
        "manual merge must keep auto_export_eligible when localStorageFolder != autoExportFolder"
    );

    // Case B: localStorageFolder == autoExportFolder with format ogg => deduplicated (eligible = 0).
    sqlx::query("UPDATE user_settings SET data = ? WHERE user_id = ?")
        .bind(
            serde_json::json!({
                "localStorageFolder": local_dir.to_string_lossy(),
                "autoExport": true,
                "autoExportFolder": local_dir.to_string_lossy(),
                "autoExportFormat": "ogg"
            })
            .to_string(),
        )
        .bind(&user_id)
        .execute(&state.db)
        .await
        .unwrap();

    let merge_same = app
        .clone()
        .oneshot(authed_json(
            "POST",
            "/api/recordings/merge",
            serde_json::json!({ "ids": ["m1", "m2"], "title": "Same Dir Merge" }),
        ))
        .await
        .unwrap();
    assert_eq!(merge_same.status(), StatusCode::CREATED);
    let merged_same_id = json(merge_same).await["id"].as_str().unwrap().to_owned();
    let eligible_same: i64 =
        sqlx::query_scalar("SELECT auto_export_eligible FROM recordings WHERE id = ?")
            .bind(&merged_same_id)
            .fetch_one(&state.db)
            .await
            .unwrap();
    assert_eq!(
        eligible_same, 0,
        "manual merge must deduplicate when localStorageFolder == autoExportFolder with matching ogg format"
    );
}
