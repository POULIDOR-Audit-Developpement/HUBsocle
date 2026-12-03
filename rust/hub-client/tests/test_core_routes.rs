// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

//! Tests de parité routes core ↔ socle Python (`hub_socle/routes/core.py`,
//! m2m.py, app.py) via tower oneshot in-process :
//! - shapes exactes `/api/health`, `/api/health/detailed`, `/api/version`,
//!   `/api/config` ;
//! - auth extracteurs montés par create_router (401/403 shapes FastAPI) ;
//! - rôles hiérarchiques + service-only ;
//! - routes admin outbox + migrations contre PostgreSQL réel (harness
//!   jetable — skip gracieux sans DATABASE_URL) ;
//! - create_router : extra métier monté, CORS + CatchPanicLayer actifs.

use std::collections::BTreeMap;
use std::fs;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use axum::body::Body;
use axum::http::request::Request;
use axum::http::{header::AUTHORIZATION, StatusCode};
use axum::routing::get;
use axum::{Json, Router};
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use base64::Engine;
use rsa::pkcs1::EncodeRsaPrivateKey;
use rsa::pkcs8::LineEnding;
use rsa::traits::PublicKeyParts;
use rsa::{RsaPrivateKey, RsaPublicKey};
use serde_json::{json, Value};
use sqlx::PgPool;
use tower::ServiceExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use hub_client::app::create_router;
use hub_client::config::Config;
use hub_client::database::apply_migrations;
use hub_client::m2m::GuaranteeSink;
use hub_client::state::AppState;

// ---------------------------------------------------------------------------
// Harness — config, clés RSA/JWKS/tokens (même pattern que test_auth.rs)
// ---------------------------------------------------------------------------

fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// Config déterministe : Hub externe figé (10.0.0.1), app_host figé,
/// POSTGRES_HOST non résolvable (.invalid — build() → pool paresseux,
/// aucun réseau), APP_SOCLE_TARGET déclarée (socle_version).
fn test_config(server: &MockServer) -> BTreeMap<String, String> {
    let uri = server.uri();
    let rest = uri.strip_prefix("http://").expect("uri http://");
    let (host, port) = rest.rsplit_once(':').expect("host:port");
    map(&[
        ("APP_SLUG", "mon-app"),
        ("APP_NAME", "Mon Application"),
        ("APP_SOCLE_TARGET", "2.36.1"),
        ("HUB_INTERNAL_HOST", host),
        ("HUB_API_PORT", port), // partagé interne/externe (même cfg socle)
        ("HUB_HOST", "10.0.0.1"),
        ("APP_HOST", "10.0.0.42"),
        ("POSTGRES_HOST", "postgres.invalid"),
        ("API_PORT", "9045"),
        ("FRONTEND_PORT", "4250"),
    ])
}

/// JWKS + config branchés sur le serveur simulé (auth initialize fonctionnel,
/// cache disque redirigé tmpdir — zéro écriture dans l'arbre source).
async fn state_with_jwks(server: &MockServer, key: &RsaPrivateKey, kid: &str) -> Arc<AppState> {
    let public = RsaPublicKey::from(key);
    let jwks = json!({
        "keys": [{
            "kty": "RSA",
            "use": "sig",
            "alg": "RS256",
            "kid": kid,
            "n": B64.encode(public.n().to_bytes_be()),
            "e": B64.encode(public.e().to_bytes_be()),
        }]
    });
    Mock::given(method("GET"))
        .and(path("/api/auth/.well-known/jwks.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(jwks))
        .mount(server)
        .await;
    let cfg = Arc::new(Config::from_map(&test_config(server)));
    // Pool paresseux (aucune DB requise pour /api/me|roles) + cache JWKS
    // tmpdir : initialize peut réussir et écrire son cache — jamais dans le
    // repo (convention G3).
    let pool = hub_client::database::connect_lazy(&cfg);
    let cache = tempfile::tempdir().expect("tmpdir").keep();
    let state = AppState::with_pool_and_jwks_cache(cfg, pool, cache.join("jwks.json"));
    state.auth.initialize().await.ok();
    state
}

/// State de test avec base injectée + JWKS servis par le serveur simulé
/// (les routes admin exigent un token valide signé par ces clés) + cache
/// JWKS en tmpdir (convention G3 : initialize peut réussir et écrire son
/// cache — jamais dans le repo). NB : sans JWKS monté, initialize échoue et
/// toute route gated répond 503 (AuthError::Unavailable) — la version
/// initiale dépendait d'un état disque résiduel pour passer (flakiness
/// corrigée au fix round 1).
async fn state_with_db(server: &MockServer, pool: PgPool, key: &RsaPrivateKey) -> Arc<AppState> {
    let public = RsaPublicKey::from(key);
    let jwks = json!({
        "keys": [{
            "kty": "RSA",
            "use": "sig",
            "alg": "RS256",
            "kid": "kid-test",
            "n": B64.encode(public.n().to_bytes_be()),
            "e": B64.encode(public.e().to_bytes_be()),
        }]
    });
    Mock::given(method("GET"))
        .and(path("/api/auth/.well-known/jwks.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(jwks))
        .mount(server)
        .await;
    let cfg = Arc::new(Config::from_map(&test_config(server)));
    let cache = tempfile::tempdir().expect("tmpdir").keep();
    let state = AppState::with_pool_and_jwks_cache(cfg, pool, cache.join("jwks.json"));
    state.auth.initialize().await.ok();
    state
}

fn generate_key() -> RsaPrivateKey {
    let mut rng = rand::thread_rng();
    RsaPrivateKey::new(&mut rng, 2048).expect("clé RSA 2048 de test")
}

fn encode_token(key: &RsaPrivateKey, kid: &str, claims: Value) -> String {
    let pem = key.to_pkcs1_pem(LineEnding::LF).expect("PEM PKCS#1");
    let encoding =
        jsonwebtoken::EncodingKey::from_rsa_pem(pem.as_bytes()).expect("encoding key RSA");
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
    header.kid = Some(kid.to_string());
    jsonwebtoken::encode(&header, &claims, &encoding).expect("encodage JWT")
}

fn token(key: &RsaPrivateKey, role: &str, token_type: &str) -> String {
    let now = chrono::Utc::now().timestamp();
    encode_token(
        key,
        "kid-test",
        json!({
            "sub": "alice",
            "apps": {"mon-app": role},
            "type": token_type,
            "exp": now + 600,
            "iat": now,
            "jti": "t1",
            "roles": [],
        }),
    )
}

async fn serve(router: Router, req: Request<Body>) -> (StatusCode, Value) {
    let response = router.oneshot(req).await.expect("réponse in-process");
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 1_048_576)
        .await
        .expect("corps lisible");
    let json = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&body).unwrap_or(Value::Null)
    };
    (status, json)
}

fn get_req(uri: &str, token: Option<&str>) -> Request<Body> {
    let mut builder = Request::builder().uri(uri);
    if let Some(token) = token {
        builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
    }
    builder.body(Body::empty()).expect("requête GET")
}

fn post_req(uri: &str, token: Option<&str>) -> Request<Body> {
    let mut builder = Request::builder().method("POST").uri(uri);
    if let Some(token) = token {
        builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
    }
    builder.body(Body::empty()).expect("requête POST")
}

async fn simple_state(server: &MockServer) -> Arc<AppState> {
    let cfg = Arc::new(Config::from_map(&test_config(server)));
    AppState::build(cfg).await.expect("assemblage AppState")
}

// ---------------------------------------------------------------------------
// Harness DB — même base jetable que test_database.rs / test_outbox.rs
// ---------------------------------------------------------------------------

struct TestDb {
    admin: PgPool,
    pool: PgPool,
    name: String,
}

fn swap_dbname(url: &str, dbname: &str) -> String {
    let (core, query) = match url.split_once('?') {
        Some((c, q)) => (c, Some(q)),
        None => (url, None),
    };
    let base = core.rsplit_once('/').map(|(b, _)| b).unwrap_or(core);
    match query {
        Some(q) => format!("{base}/{dbname}?{q}"),
        None => format!("{base}/{dbname}"),
    }
}

async fn setup_test_db() -> Option<TestDb> {
    let base = std::env::var("DATABASE_URL")
        .or_else(|_| std::env::var("HUB_TEST_DATABASE_URL"))
        .ok()
        .filter(|u| !u.is_empty())?;
    let admin = match PgPool::connect(&base).await {
        Ok(pool) => pool,
        Err(err) => {
            eprintln!("⏭️ SKIP test core routes : DATABASE_URL injoignable ({err})");
            return None;
        }
    };
    let name = format!(
        "hub_client_test_{}",
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
    );
    if let Err(err) = sqlx::query(&format!("CREATE DATABASE {name}"))
        .execute(&admin)
        .await
    {
        eprintln!("⏭️ SKIP test core routes : CREATE DATABASE impossible ({err})");
        return None;
    }
    let pool = match PgPool::connect(&swap_dbname(&base, &name)).await {
        Ok(pool) => pool,
        Err(err) => {
            eprintln!("⏭️ SKIP test core routes : connexion base test impossible ({err})");
            return None;
        }
    };
    Some(TestDb { admin, pool, name })
}

impl TestDb {
    async fn teardown(self) {
        self.pool.close().await;
        let _ = sqlx::query(&format!(
            "DROP DATABASE IF EXISTS {} WITH (FORCE)",
            self.name
        ))
        .execute(&self.admin)
        .await;
        self.admin.close().await;
    }
}

// ---------------------------------------------------------------------------
// Tests — shapes core (aucune base requise)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_health_shape_exact() {
    let server = MockServer::start().await;
    let state = simple_state(&server).await;
    let router = create_router(state.clone(), Router::new());

    let (status, body) = serve(router, get_req("/api/health", None)).await;
    assert_eq!(status, StatusCode::OK);
    let obj = body.as_object().expect("health objet JSON");
    // 7 champs exacts (parité routes/core.py:31-39).
    assert_eq!(
        obj.keys().collect::<Vec<_>>(),
        vec![
            "status",
            "app",
            "version",
            "socle_version",
            "timestamp",
            "uptime_seconds",
            "hub_connected"
        ]
    );
    assert_eq!(body["status"], "healthy");
    assert_eq!(body["app"], "mon-app");
    assert_eq!(
        body["socle_version"], "2.36.1",
        "socle_version = APP_SOCLE_TARGET"
    );
    assert_eq!(body["hub_connected"], false, "non enregistrée au boot test");
    assert!(body["version"].is_string());
    assert!(body["timestamp"].is_string(), "timestamp via HubClock");
    chrono::DateTime::parse_from_rfc3339(body["timestamp"].as_str().unwrap())
        .expect("timestamp RFC3339");
    assert!(body["uptime_seconds"].is_number(), "uptime en secondes");
}

#[tokio::test]
async fn test_health_detailed_hub_block() {
    let server = MockServer::start().await;
    let state = simple_state(&server).await;
    let router = create_router(state.clone(), Router::new());

    let (status, body) = serve(router, get_req("/api/health/detailed", None)).await;
    assert_eq!(status, StatusCode::OK);
    // status dégradé : app non enregistrée (parité "healthy" if registered).
    assert_eq!(body["status"], "degraded");
    assert_eq!(
        body["app"],
        json!({"slug": "mon-app", "name": "Mon Application", "version": body["app"]["version"]})
    );
    // Bloc hub (parité routes/core.py:97-102) ; api_url = HUB_HOST:HUB_API_PORT.
    let hub_port = server
        .uri()
        .rsplit_once(':')
        .map(|(_, p)| p.to_string())
        .expect("port wiremock");
    let hub = &body["hub"];
    assert!(hub.is_object());
    assert_eq!(hub["connected"], false);
    assert!(hub["can_authenticate"].is_boolean());
    assert_eq!(
        hub["m2m_token_available"],
        Value::Null,
        "IS_SHARED=false → null (parité)"
    );
    assert_eq!(hub["api_url"], format!("http://10.0.0.1:{hub_port}"));
    // Bloc services.
    let services = &body["services"];
    assert_eq!(services["discovered_count"], 0);
    assert_eq!(services["cache_age_seconds"], Value::Null);
    assert_eq!(services["services"], json!([]));
    // Outbox (shape stats), jwks_cache, config.
    assert!(body["outbox"].is_object());
    assert!(body["outbox"].get("total").is_some());
    assert!(body["jwks_cache"].is_object());
    assert_eq!(body["config"], json!({"is_shared": false, "debug": false}));
}

/// Santé véridique : app enregistrée + mint refusé (403 SA désactivé) → hub_connected false.
#[tokio::test]
async fn test_health_hub_connected_false_while_m2m_unavailable() {
    let server = MockServer::start().await;
    // Hub strict, app « pending » : tout mint est refusé en 403 (SA inactif).
    Mock::given(method("POST"))
        .and(path("/api/auth/token"))
        .respond_with(ResponseTemplate::new(403))
        .mount(&server)
        .await;
    // State isolé (pas simple_state : le storage doit être en tempdir) +
    // credentials pré-chargées (fichier version courante → cache-hit register).
    let tmp = tempfile::tempdir().expect("tmpdir").keep();
    let storage = tmp.join("storage");
    fs::create_dir_all(&storage).expect("dossier storage");
    let cfg = Arc::new(Config::from_map(&test_config(&server)));
    let pool = hub_client::database::connect_lazy(&cfg);
    let state =
        AppState::with_pool_isolated(cfg.clone(), pool, storage.clone(), tmp.join("jwks.json"));
    fs::write(
        storage.join(".hub_credentials"),
        format!("cid-1\nsec-1\n{}", cfg.app_version()),
    )
    .expect("credentials préchargées");
    state.is_registered.store(true, Ordering::Relaxed);
    assert!(
        state.m2m.get_token().await.is_err(),
        "app pending : le mint est refusé"
    );

    let (_, health) = serve(
        create_router(state.clone(), Router::new()),
        get_req("/api/health", None),
    )
    .await;
    assert_eq!(
        health["hub_connected"], false,
        "mint refusé → hub_connected faux (faux vert Hub strict)"
    );
    let (_, detailed) = serve(
        create_router(state.clone(), Router::new()),
        get_req("/api/health/detailed", None),
    )
    .await;
    assert_eq!(detailed["hub"]["connected"], false);
    assert_eq!(
        detailed["status"], "degraded",
        "contrat : status healthy ssi hub.connected"
    );
}

#[tokio::test]
async fn test_config_shape() {
    let server = MockServer::start().await;
    let state = simple_state(&server).await;
    let router = create_router(state.clone(), Router::new());

    let (status, body) = serve(router, get_req("/api/config", None)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body.as_object()
            .expect("config objet")
            .keys()
            .collect::<Vec<_>>(),
        vec![
            "app_slug",
            "app_name",
            "hub_frontend_url",
            "hub_api_url",
            "api_url"
        ]
    );
    assert_eq!(body["app_slug"], "mon-app");
    assert_eq!(body["app_name"], "Mon Application");
    // hub_frontend_url = frontend du HUB (HUB_FRONTEND_PORT défaut 80), pas
    // le FRONTEND_PORT de l'app (parité Settings.hub_frontend_url).
    assert_eq!(body["hub_frontend_url"], "http://10.0.0.1:80");
    let hub_port = server
        .uri()
        .rsplit_once(':')
        .map(|(_, p)| p.to_string())
        .expect("port wiremock");
    assert_eq!(body["hub_api_url"], format!("http://10.0.0.1:{hub_port}"));
    assert_eq!(body["api_url"], "http://10.0.0.42:9045");
}

#[tokio::test]
async fn test_version_shape() {
    let server = MockServer::start().await;
    let state = simple_state(&server).await;
    let router = create_router(state.clone(), Router::new());

    let (status, body) = serve(router, get_req("/api/version", None)).await;
    assert_eq!(status, StatusCode::OK);
    // Parité routes/core.py:153-160 (4 champs).
    assert_eq!(
        body.as_object()
            .expect("version objet")
            .keys()
            .collect::<Vec<_>>(),
        vec!["version", "socle_version", "app", "name"]
    );
    assert_eq!(body["socle_version"], "2.36.1");
    assert_eq!(body["app"], "mon-app");
    assert_eq!(body["name"], "Mon Application");
}

// ---------------------------------------------------------------------------
// Tests — auth extracteurs (JWKS simulé, tokens RSA réels)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_me_requires_auth() {
    let server = MockServer::start().await;
    let key = generate_key();
    let state = state_with_jwks(&server, &key, "kid-test").await;
    let router = create_router(state.clone(), Router::new());

    // Sans bearer → 401 parité auth.py:779 (HTTPBearer auto_error=False).
    let (status, body) = serve(router.clone(), get_req("/api/me", None)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body, json!({"detail": "Token d'authentification requis"}));

    // Token illisible → 401, détail = message de validation Python
    // (kid lookup avant signature → « Clé de signature inconnue… »).
    let (status, body) = serve(router.clone(), get_req("/api/me", Some("garbage"))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(
        body["detail"]
            .as_str()
            .is_some_and(|d| d.starts_with("Clé de signature inconnue")),
        "détail parité Python attendu : {body}"
    );

    // Token valide (rôle admin sur mon-app) → shape UserInfo.
    let bearer = token(&key, "admin", "user");
    let (status, body) = serve(router, get_req("/api/me", Some(&bearer))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({"username": "alice", "app_role": "admin", "is_service_account": false})
    );
}

#[tokio::test]
async fn test_role_endpoints_and_shapes() {
    let server = MockServer::start().await;
    let key = generate_key();
    let state = state_with_jwks(&server, &key, "kid-test").await;
    let router = create_router(state.clone(), Router::new());

    // Public sans auth.
    let (status, body) = serve(router.clone(), get_req("/api/public", None)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({"message": "Cet endpoint est accessible à tous", "authenticated": false})
    );

    // Protected : message + user + app_role + token_type.
    let viewer = token(&key, "viewer", "user");
    let (status, body) = serve(router.clone(), get_req("/api/protected", Some(&viewer))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["message"], "Bienvenue ! Vous êtes authentifié.");
    assert_eq!(body["user"], "alice");
    assert_eq!(body["app_role"], "viewer");
    assert_eq!(body["token_type"], "user");

    // Rôles hiérarchiques : viewer passe viewer-only (200) mais PAS admin-only.
    let (status, body) = serve(router.clone(), get_req("/api/viewer-only", Some(&viewer))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({"message": "Accès viewer accordé", "user": "alice", "role": "viewer"})
    );
    let (status, body) = serve(router.clone(), get_req("/api/admin-only", Some(&viewer))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        body,
        json!({"detail": "Rôle insuffisant. Requis: admin, Actuel: viewer"})
    );

    // Chemin nominal admin + manager + user.
    let admin = token(&key, "admin", "user");
    let (status, body) = serve(router.clone(), get_req("/api/admin-only", Some(&admin))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["message"], "Accès admin accordé");
    let manager = token(&key, "manager", "user");
    let (status, body) = serve(router.clone(), get_req("/api/manager-only", Some(&manager))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["message"], "Accès manager accordé");
    let user = token(&key, "user", "user");
    let (status, body) = serve(router.clone(), get_req("/api/user-only", Some(&user))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["message"], "Accès user accordé");

    // service-only : compte utilisateur → 403 (shape auth.py:950) ; token
    // service → 200.
    let (status, body) = serve(router.clone(), get_req("/api/service-only", Some(&admin))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        body,
        json!({"detail": "Accès réservé aux service accounts"})
    );
    let service = token(&key, "service", "service");
    let (status, body) = serve(router, get_req("/api/service-only", Some(&service))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({"message": "Accès service account accordé", "service": "alice", "token_type": "service"})
    );
}

// ---------------------------------------------------------------------------
// Tests — routes admin outbox + migrations (PostgreSQL réel)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_outbox_admin_routes_and_migrations() {
    let Some(db) = setup_test_db().await else {
        return;
    };
    apply_migrations(
        &db.pool,
        vec![std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations")],
    )
    .await
    .expect("migrations crate");

    let server = MockServer::start().await;
    let key = generate_key();
    let state = state_with_db(&server, db.pool.clone(), &key).await;
    let router = create_router(state.clone(), Router::new());
    let admin = token(&key, "admin", "user");
    let viewer = token(&key, "viewer", "user");

    // /api/outbox/stats : admin → shape stats exacte.
    let (status, body) = serve(router.clone(), get_req("/api/outbox/stats", Some(&admin))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body.as_object()
            .expect("stats objet")
            .keys()
            .collect::<Vec<_>>(),
        vec![
            "total",
            "pending",
            "in_progress",
            "delivered",
            "failed",
            "last_message_at"
        ]
    );
    assert_eq!(body["total"], 0);

    // Non-admin → 403 parité auth.py:852.
    let (status, body) = serve(router.clone(), get_req("/api/outbox/stats", Some(&viewer))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        body,
        json!({"detail": "Rôle insuffisant. Requis: admin, Actuel: viewer"})
    );

    // retry sur un id absent → 404 parité (detail exact).
    let (status, body) = serve(
        router.clone(),
        post_req("/api/outbox/4242/retry", Some(&admin)),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        body,
        json!({"detail": "Message #4242 introuvable ou pas en échec"})
    );

    // cleanup → shape parité.
    let (status, body) = serve(
        router.clone(),
        post_req("/api/outbox/cleanup", Some(&admin)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({"success": true, "message": "Nettoyage effectué"})
    );

    // Cycle complet : dead letter → retry route → pending.
    let id = {
        let sink: Arc<dyn GuaranteeSink> = state.outbox.clone();
        sink.enqueue(
            "http://127.0.0.1:1/hook".to_string(),
            "POST".to_string(),
            None,
            None,
            Some("hub".to_string()),
            Some(json!({"type": "m2m", "slug": "hub"})),
            1,
        )
        .await
    };
    assert_eq!(
        state.outbox.process_batch_once().await,
        1,
        "dead letter posée"
    );
    let (status, body) = serve(
        router.clone(),
        post_req(&format!("/api/outbox/{id}/retry"), Some(&admin)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["success"], true);
    assert_eq!(
        body["message"],
        format!("Message #{id} remis en file d'attente")
    );

    // /api/migrations : liste 090+ triée (parité routes/core.py:240-264).
    let (status, body) = serve(router.clone(), get_req("/api/migrations", Some(&admin))).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["count"].is_number());
    assert!(body["count"].as_i64().expect("count") >= 2, "090 + 091");
    let versions: Vec<&str> = body["migrations"]
        .as_array()
        .expect("migrations tableau")
        .iter()
        .map(|m| m["version"].as_str().expect("version"))
        .collect();
    assert_eq!(versions, vec!["090", "091"], "tri par version");
    assert!(body["migrations"][0]["filename"].is_string());
    assert!(body["migrations"][0]["applied_at"].is_string());

    // Non-admin → 403.
    let (status, _) = serve(router, get_req("/api/migrations", Some(&viewer))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    db.teardown().await;
}

// ---------------------------------------------------------------------------
// Tests — create_router : extra métier + CORS + CatchPanicLayer
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_extra_routes_mounted_last() {
    let server = MockServer::start().await;
    let state = simple_state(&server).await;
    let extra = Router::new().route(
        "/api/business/ping",
        get(|| async { Json(json!({"pong": true})) }),
    );
    let router = create_router(state.clone(), extra);

    // Route métier (extra) accessible.
    let (status, body) = serve(router.clone(), get_req("/api/business/ping", None)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({"pong": true}));
    // Route core toujours accessible à côté du extra.
    let (status, body) = serve(router, get_req("/api/version", None)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["app"], "mon-app");
}

#[tokio::test]
async fn test_cors_and_catch_panic_layers() {
    let server = MockServer::start().await;
    let state = simple_state(&server).await;
    let extra = Router::new().route(
        "/api/business/boom",
        get(|| async { panic!("💥 route paniquée — CatchPanicLayer doit contenir") }),
    );
    let router = create_router(state.clone(), extra);

    // Preflight CORS : Origin autorisée → Access-Control-Allow-Origin.
    let preflight = Request::builder()
        .method("OPTIONS")
        .uri("/api/health")
        .header("Origin", "http://localhost:4250")
        .header("Access-Control-Request-Method", "GET")
        .body(Body::empty())
        .expect("preflight");
    let response = router.clone().oneshot(preflight).await.expect("réponse");
    assert_eq!(response.status(), StatusCode::OK);
    let allow_origin = response
        .headers()
        .get("access-control-allow-origin")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    assert_eq!(
        allow_origin, "http://localhost:4250",
        "origine FRONTEND_PORT autorisée"
    );

    // Origin non autorisée → pas d'Allow-Origin échoé.
    let preflight = Request::builder()
        .method("OPTIONS")
        .uri("/api/health")
        .header("Origin", "http://evil.example:1234")
        .header("Access-Control-Request-Method", "GET")
        .body(Body::empty())
        .expect("preflight evil");
    let response = router.clone().oneshot(preflight).await.expect("réponse");
    assert!(
        response
            .headers()
            .get("access-control-allow-origin")
            .is_none(),
        "origine inconnue rejetée"
    );

    // Panic d'un handler → 500 (CatchPanicLayer), pas un crash du serveur.
    let (status, _) = serve(router, get_req("/api/business/boom", None)).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
}
