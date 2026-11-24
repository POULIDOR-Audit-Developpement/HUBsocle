// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

//! Tests de parité auth ↔ socle Python (`hub_socle/auth.py`) :
//! JWKS RS256 + validation exp-SEULE (aud/iss ignorés), cascade cache
//! mémoire → PEM → cache disque, refresh JWKS + retry unique sur kid
//! inconnu, rôles hiérarchiques (SERVICE==3), extracteurs axum (shapes
//! 401/403 FastAPI).
//!
//! Hub simulé in-process (wiremock), clés RSA générées en test (rsa + rand),
//! cache disque redirigé vers un tmpdir (aucune écriture dans le repo).

use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;

use axum::body::Body;
use axum::http::request::Request;
use axum::http::{header::AUTHORIZATION, StatusCode};
use axum::routing::get;
use axum::{Extension, Router};
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use base64::Engine;
use chrono::{DateTime, Duration, Utc};
use rsa::pkcs1::EncodeRsaPrivateKey;
use rsa::pkcs8::{EncodePublicKey, LineEnding};
use rsa::traits::PublicKeyParts;
use rsa::{RsaPrivateKey, RsaPublicKey};
use serde_json::{json, Value};
use tower::ServiceExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use hub_client::auth::{require_role, AuthError, HubAuth, HubUser, RoleGuard, RoleLevel};
use hub_client::config::Config;

// ---------------------------------------------------------------------------
// Helpers — config de test, clés RSA, JWKS, tokens
// ---------------------------------------------------------------------------

fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn test_config(server: &MockServer) -> Config {
    let uri = server.uri();
    let rest = uri.strip_prefix("http://").expect("uri http://");
    let (host, port) = rest.rsplit_once(':').expect("host:port");
    Config::from_map(&map(&[
        ("APP_SLUG", "mon-app"),
        ("HUB_INTERNAL_HOST", host),
        ("HUB_API_PORT", port),
        ("APP_HOST", "10.0.0.42"),
    ]))
}

fn generate_key() -> RsaPrivateKey {
    let mut rng = rand::thread_rng();
    RsaPrivateKey::new(&mut rng, 2048).expect("clé RSA 2048 de test")
}

/// JWK publique (kty RSA, n/e base64url) — même shape que le JWKS réel du Hub.
fn public_jwk(key: &RsaPrivateKey, kid: &str) -> Value {
    let public = RsaPublicKey::from(key);
    json!({
        "kty": "RSA",
        "use": "sig",
        "alg": "RS256",
        "kid": kid,
        "n": B64.encode(public.n().to_bytes_be()),
        "e": B64.encode(public.e().to_bytes_be()),
    })
}

/// PEM SPKI de la clé publique (shape servi par GET /api/auth/public-key).
fn public_key_pem(key: &RsaPrivateKey) -> String {
    RsaPublicKey::from(key)
        .to_public_key_pem(LineEnding::LF)
        .expect("PEM SPKI")
}

fn encode_token(key: &RsaPrivateKey, kid: &str, claims: Value) -> String {
    let pem = key.to_pkcs1_pem(LineEnding::LF).expect("PEM PKCS#1");
    let encoding =
        jsonwebtoken::EncodingKey::from_rsa_pem(pem.as_bytes()).expect("encoding key RSA");
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
    header.kid = Some(kid.to_string());
    jsonwebtoken::encode(&header, &claims, &encoding).expect("encodage JWT")
}

fn claims(exp_offset_secs: i64) -> Value {
    let now = Utc::now().timestamp();
    json!({
        "sub": "alice",
        "apps": {"mon-app": "user"},
        "type": "user",
        "exp": now + exp_offset_secs,
        "iat": now,
        "jti": "t1",
        "roles": [],
    })
}

async fn mount_jwks(server: &MockServer, keys: Vec<Value>) {
    Mock::given(method("GET"))
        .and(path("/api/auth/.well-known/jwks.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "keys": keys })))
        .mount(server)
        .await;
}

async fn mount_public_key(server: &MockServer, pem: &str) {
    Mock::given(method("GET"))
        .and(path("/api/auth/public-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "public_key": pem })))
        .mount(server)
        .await;
}

async fn jwks_hits(server: &MockServer) -> usize {
    server
        .received_requests()
        .await
        .expect("requêtes wiremock enregistrées")
        .iter()
        .filter(|r| r.url.path() == "/api/auth/.well-known/jwks.json")
        .count()
}

/// HubAuth de test : cache disque redirigé vers un tmpdir (jamais
/// storage/ du repo), comme en prod le chemin est relatif au cwd du conteneur.
fn auth_with_cache(config: &Config, cache_file: &std::path::Path) -> Arc<HubAuth> {
    Arc::new(HubAuth::new(Arc::new(config.clone())).with_cache_path(cache_file.to_path_buf()))
}

// ---------------------------------------------------------------------------
// Validation JWT
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_valid_token_accepted_rs256() {
    let server = MockServer::start().await;
    let key = generate_key();
    mount_jwks(&server, vec![public_jwk(&key, "kid-a")]).await;
    let config = test_config(&server);
    let dir = tempfile::tempdir().expect("tmpdir");
    let auth = auth_with_cache(&config, &dir.path().join("cache.json"));
    auth.initialize()
        .await
        .expect("initialize best-effort, jamais d'erreur");

    let token = encode_token(&key, "kid-a", claims(600));
    let payload = auth.validate(&token).await.expect("token valide accepté");
    assert_eq!(payload.sub, "alice");
    assert_eq!(payload.token_type, "user");
    assert_eq!(payload.get_app_role("mon-app"), Some("user"));
    assert_eq!(
        payload.get_app_role_level("mon-app"),
        RoleLevel::USER.level()
    );
    assert!(!payload.is_service_account());
}

#[tokio::test]
async fn test_expired_token_401() {
    let server = MockServer::start().await;
    let key = generate_key();
    mount_jwks(&server, vec![public_jwk(&key, "kid-a")]).await;
    let config = test_config(&server);
    let dir = tempfile::tempdir().expect("tmpdir");
    let auth = auth_with_cache(&config, &dir.path().join("cache.json"));
    auth.initialize()
        .await
        .expect("initialize best-effort, jamais d'erreur");

    let token = encode_token(&key, "kid-a", claims(-120));
    let err = auth
        .validate(&token)
        .await
        .expect_err("token expiré refusé");
    assert!(matches!(err, AuthError::Expired), "erreur: {err:?}");
}

#[tokio::test]
async fn test_token_validation_ignores_aud_iss() {
    // Parité exacte auth.py:499-504 : options={"verify_exp": True} — ni aud
    // ni iss ne sont validés (le Hub est le seul émetteur, réseau interne).
    let server = MockServer::start().await;
    let key = generate_key();
    mount_jwks(&server, vec![public_jwk(&key, "kid-a")]).await;
    let config = test_config(&server);
    let dir = tempfile::tempdir().expect("tmpdir");
    let auth = auth_with_cache(&config, &dir.path().join("cache.json"));
    auth.initialize()
        .await
        .expect("initialize best-effort, jamais d'erreur");

    let mut payload = claims(600);
    payload["aud"] = json!(["application-totalement-autre"]);
    payload["iss"] = json!("https://hub-mal place.example");
    let token = encode_token(&key, "kid-a", payload);
    let decoded = auth
        .validate(&token)
        .await
        .expect("aud/iss arbitraires acceptés (parité exp-only)");
    assert_eq!(decoded.sub, "alice");
}

#[tokio::test]
async fn test_unknown_kid_refreshes_jwks_once() {
    // kid inconnu → 1 refresh JWKS async + 1 retry → toujours inconnu → 401.
    // wiremock compteur : JWKS servi 2 fois max (initialize + refresh).
    let server = MockServer::start().await;
    let key_a = generate_key();
    let key_b = generate_key();
    mount_jwks(&server, vec![public_jwk(&key_a, "kid-a")]).await;
    let config = test_config(&server);
    let dir = tempfile::tempdir().expect("tmpdir");
    let auth = auth_with_cache(&config, &dir.path().join("cache.json"));
    auth.initialize()
        .await
        .expect("initialize best-effort, jamais d'erreur");
    assert_eq!(jwks_hits(&server).await, 1, "initialize = 1 fetch JWKS");

    let token_a = encode_token(&key_a, "kid-a", claims(600));
    auth.validate(&token_a).await.expect("kid-a connu");

    let token_b = encode_token(&key_b, "kid-b", claims(600));
    let err = auth.validate(&token_b).await.expect_err("kid-b inconnu");
    assert!(matches!(err, AuthError::UnknownKey(_)), "erreur: {err:?}");

    let hits = jwks_hits(&server).await;
    assert_eq!(
        hits, 2,
        "exactement 1 refresh (initialize + refresh), eu {hits}"
    );
}

#[tokio::test]
async fn test_pem_fallback_when_jwks_down() {
    // JWKS indisponible (404) → initialize bascule sur la clé PEM ; un token
    // avec kid inconnu (cascade PEM) est quand même validé.
    let server = MockServer::start().await;
    let key = generate_key();
    mount_public_key(&server, &public_key_pem(&key)).await;
    let config = test_config(&server);
    let dir = tempfile::tempdir().expect("tmpdir");
    let auth = auth_with_cache(&config, &dir.path().join("cache.json"));
    auth.initialize()
        .await
        .expect("initialize best-effort, jamais d'erreur"); // best-effort : JWKS down, PEM ok

    let token = encode_token(&key, "kid-nulle-part", claims(600));
    let payload = auth
        .validate(&token)
        .await
        .expect("fallback PEM valide le token");
    assert_eq!(payload.sub, "alice");
}

// ---------------------------------------------------------------------------
// Cache disque persistant
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_disk_cache_written_and_reloaded() {
    let server = MockServer::start().await;
    let key = generate_key();
    mount_jwks(&server, vec![public_jwk(&key, "kid-a")]).await;
    let config = test_config(&server);
    let dir = tempfile::tempdir().expect("tmpdir");
    let cache_file = dir.path().join("hub_jwks_cache.json");

    let auth1 = auth_with_cache(&config, &cache_file);
    auth1.initialize().await.expect("initialize best-effort");
    assert!(cache_file.exists(), "cache disque écrit après fetch JWKS");
    let data: Value =
        serde_json::from_str(&fs::read_to_string(&cache_file).expect("lecture cache"))
            .expect("JSON valide");
    assert_eq!(
        data["keys"].as_array().map(Vec::len),
        Some(1),
        "shape exact : keys[] du JWKS"
    );
    let cached_at: DateTime<Utc> = data["cached_at"]
        .as_str()
        .expect("cached_at présent")
        .parse()
        .expect("cached_at ISO 8601 parsable");
    let _ = cached_at;
    assert_eq!(
        data["hub_url"],
        json!(config.hub_api_internal_url()),
        "hub_url mémorisé"
    );
    // Statut de cache sérialisable (miroir get_jwks_cache_status, T8 /health).
    let status = auth1.jwks_cache_status();
    assert_eq!(status["memory_cache"]["has_keys"], json!(true));

    // Hub désormais injoignable (serveur sans mount) → reload du cache disque.
    let auth2 = auth_with_cache(&config, &cache_file);
    auth2.initialize().await.expect("initialize best-effort");
    let token = encode_token(&key, "kid-a", claims(600));
    let payload = auth2
        .validate(&token)
        .await
        .expect("clé rechargée depuis le cache disque");
    assert_eq!(payload.sub, "alice");
}

// ---------------------------------------------------------------------------
// Task 1 (parité socle) — écriture atomique du cache JWKS (tmp+rename)
// ---------------------------------------------------------------------------

/// Inode d'un fichier (sonde « remplacement atomique » : rename → nouvelle
/// inode, troncature en place → même inode).
fn inode_of(path: &std::path::Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(path).expect("metadata inode").ino()
}

#[tokio::test]
async fn test_disk_cache_write_is_atomic_replace() {
    // Cache JWKS réécrit par fetch → REMPLACEMENT de l'entrée (tmp+rename),
    // jamais une troncature en place qu'un lecteur concurrent (autre instance
    // sur le volume partagé) lirait déchirée. Sonde : l'inode change + aucun
    // résidu .tmp.<pid>.
    let server = MockServer::start().await;
    let key = generate_key();
    mount_jwks(&server, vec![public_jwk(&key, "kid-a")]).await;
    let config = test_config(&server);
    let dir = tempfile::tempdir().expect("tmpdir");
    let cache_file = dir.path().join("hub_jwks_cache.json");

    // Cache préexistant (périmé) : initialize fetch les JWKS puis réécrit.
    let stale = json!({
        "keys": [],
        "cached_at": (Utc::now() - Duration::days(8)).to_rfc3339(),
        "hub_url": config.hub_api_internal_url(),
    });
    fs::write(&cache_file, serde_json::to_string(&stale).expect("json")).expect("écriture cache");
    let inode_before = inode_of(&cache_file);

    let auth = auth_with_cache(&config, &cache_file);
    auth.initialize()
        .await
        .expect("initialize best-effort, jamais d'erreur");

    assert!(cache_file.exists(), "cache réécrit après fetch JWKS");
    assert_ne!(
        inode_of(&cache_file),
        inode_before,
        "remplacement atomique attendu (tmp+rename) — le cache ne doit \
         jamais être tronqué en place"
    );
    let leftovers: Vec<String> = fs::read_dir(dir.path())
        .expect("lire dir")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.contains(".tmp."))
        .collect();
    assert!(
        leftovers.is_empty(),
        "pas de fichier .tmp.<pid> résiduel : {leftovers:?}"
    );
}

#[tokio::test]
async fn test_disk_cache_expired_after_7_days() {
    // Cache > 7 jours → ignoré ; hub_url différent → ignoré aussi.
    let server = MockServer::start().await; // SANS mount : Hub down
    let key = generate_key();
    let config = test_config(&server);
    let dir = tempfile::tempdir().expect("tmpdir");
    let cache_file = dir.path().join("hub_jwks_cache.json");

    let stale = json!({
        "keys": [public_jwk(&key, "kid-a")],
        "cached_at": (Utc::now() - Duration::days(8)).to_rfc3339(),
        "hub_url": config.hub_api_internal_url(),
    });
    fs::write(&cache_file, serde_json::to_string(&stale).expect("json")).expect("écriture cache");
    let auth = auth_with_cache(&config, &cache_file);
    auth.initialize()
        .await
        .expect("initialize best-effort, jamais d'erreur"); // ne panique jamais (best-effort)
    let token = encode_token(&key, "kid-a", claims(600));
    let err = auth
        .validate(&token)
        .await
        .expect_err("cache expiré rejeté");
    assert!(
        matches!(err, AuthError::UnknownKey(_) | AuthError::Unavailable),
        "erreur: {err:?}"
    );

    // hub_url ≠ courant → cache d'un autre Hub, rejeté même frais.
    let wrong_hub = json!({
        "keys": [public_jwk(&key, "kid-a")],
        "cached_at": Utc::now().to_rfc3339(),
        "hub_url": "http://autre-hub:8000",
    });
    fs::write(
        &cache_file,
        serde_json::to_string(&wrong_hub).expect("json"),
    )
    .expect("écriture cache");
    let auth2 = auth_with_cache(&config, &cache_file);
    auth2.initialize().await.expect("initialize best-effort");
    let err2 = auth2
        .validate(&token)
        .await
        .expect_err("cache autre Hub rejeté");
    assert!(
        matches!(err2, AuthError::UnknownKey(_) | AuthError::Unavailable),
        "erreur: {err2:?}"
    );
}

// ---------------------------------------------------------------------------
// Rôles
// ---------------------------------------------------------------------------

fn payload_with(
    apps: &[(&str, &str)],
    token_type: &str,
    roles: &[&str],
) -> hub_client::auth::TokenPayload {
    hub_client::auth::TokenPayload {
        sub: "bob".to_string(),
        apps: apps
            .iter()
            .map(|(a, r)| (a.to_string(), r.to_string()))
            .collect(),
        token_type: token_type.to_string(),
        exp: 0,
        iat: 0,
        jti: "j1".to_string(),
        roles: roles.iter().map(|r| r.to_string()).collect(),
        tags: None,
        tags_primary: None,
    }
}

#[test]
fn test_role_levels_hierarchy() {
    // SERVICE == MANAGER == 3 (parité IntEnum Python) ; hiérarchie stricte.
    assert_eq!(RoleLevel::SERVICE, RoleLevel::MANAGER);
    assert_eq!(RoleLevel::SERVICE.level(), 3);
    assert_eq!(RoleLevel::VIEWER.level(), 1);
    assert_eq!(RoleLevel::USER.level(), 2);
    assert_eq!(RoleLevel::MANAGER.level(), 3);
    assert_eq!(RoleLevel::ADMIN.level(), 4);
    assert!(RoleLevel::VIEWER < RoleLevel::USER);
    assert!(RoleLevel::USER < RoleLevel::MANAGER);
    assert!(RoleLevel::MANAGER < RoleLevel::ADMIN);

    // Mapping strings viewer|user|manager|admin|service.
    assert_eq!(RoleLevel::from_role_name("viewer"), Some(RoleLevel::VIEWER));
    assert_eq!(RoleLevel::from_role_name("user"), Some(RoleLevel::USER));
    assert_eq!(
        RoleLevel::from_role_name("manager"),
        Some(RoleLevel::MANAGER)
    );
    assert_eq!(RoleLevel::from_role_name("admin"), Some(RoleLevel::ADMIN));
    assert_eq!(
        RoleLevel::from_role_name("service"),
        Some(RoleLevel::SERVICE)
    );
    assert_eq!(RoleLevel::from_role_name("superadmin"), None);

    // get_app_role_level : rôle inconnu ou app absente → 0.
    let mut user = payload_with(&[("mon-app", "admin")], "user", &[]);
    assert_eq!(user.get_app_role_level("mon-app"), 4);
    assert_eq!(user.get_app_role_level("autre-app"), 0);
    user.apps
        .insert("bizare".to_string(), "role-inconnu".to_string());
    assert_eq!(user.get_app_role_level("bizare"), 0);

    // is_service_account : 3 signaux (type, claim roles, rôle app littéral).
    assert!(payload_with(&[], "service", &[]).is_service_account());
    assert!(payload_with(&[], "service_account", &[]).is_service_account());
    assert!(payload_with(&[], "user", &["service_account"]).is_service_account());
    assert!(payload_with(&[("mon-app", "service")], "user", &[]).is_service_account());
    assert!(!payload_with(&[("mon-app", "admin")], "user", &[]).is_service_account());
}

#[tokio::test]
async fn test_token_tags_tolerant_extraction() {
    // tags/tags_primary : malformés → None sans erreur (tokens anciens).
    let server = MockServer::start().await;
    let key = generate_key();
    mount_jwks(&server, vec![public_jwk(&key, "kid-a")]).await;
    let config = test_config(&server);
    let dir = tempfile::tempdir().expect("tmpdir");
    let auth = auth_with_cache(&config, &dir.path().join("cache.json"));
    auth.initialize()
        .await
        .expect("initialize best-effort, jamais d'erreur");

    let mut valid = claims(600);
    valid["tags"] = json!({"theme": ["dark", "compact"], "vue": ["grid"]});
    valid["tags_primary"] = json!({"theme": "dark"});
    let p = auth
        .validate(&encode_token(&key, "kid-a", valid))
        .await
        .expect("tags valides");
    assert_eq!(
        p.tags,
        Some(json!({"theme": ["dark", "compact"], "vue": ["grid"]}))
    );
    assert_eq!(p.tags_primary, Some(json!({"theme": "dark"})));

    let mut malformed = claims(600);
    malformed["tags"] = json!("pas-un-dict");
    malformed["tags_primary"] = json!({"theme": ["liste-pas-string"]});
    let p2 = auth
        .validate(&encode_token(&key, "kid-a", malformed))
        .await
        .expect("extraction tolérante : jamais d'erreur");
    assert_eq!(p2.tags, None, "tags non-dict → None");
    assert_eq!(p2.tags_primary, None, "tags_primary invalide → None");
}

// ---------------------------------------------------------------------------
// Extracteurs axum — shapes 401/403 FastAPI
// ---------------------------------------------------------------------------

async fn me_handler(user: HubUser) -> String {
    user.user.sub
}

async fn admin_handler(guard: RoleGuard) -> String {
    guard.payload().sub.clone()
}

fn test_router(auth: Arc<HubAuth>) -> Router {
    Router::new()
        .route("/me", get(me_handler))
        .route(
            "/admin",
            get(admin_handler).route_layer(Extension(require_role(RoleLevel::ADMIN))),
        )
        .layer(Extension(auth))
}

async fn send_request(app: Router, path: &str, bearer: Option<&str>) -> (StatusCode, String, bool) {
    let mut builder = Request::builder().method("GET").uri(path);
    if let Some(token) = bearer {
        builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
    }
    let response = app
        .oneshot(builder.body(Body::empty()).expect("requête vide"))
        .await
        .expect("service répond");
    let status = response.status();
    let www_authenticate = response
        .headers()
        .get("www-authenticate")
        .map(|v| v == "Bearer")
        .unwrap_or(false);
    let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .expect("corps lisible");
    (
        status,
        String::from_utf8_lossy(&body).to_string(),
        www_authenticate,
    )
}

/// Detail JSON d'une réponse d'erreur (`{"detail": …}` shape FastAPI).
fn detail_of(body: &str) -> Value {
    serde_json::from_str(body).expect("corps d'erreur JSON shape FastAPI")
}

async fn router_with_valid_token() -> (Router, String) {
    let server = MockServer::start().await;
    let key = generate_key();
    mount_jwks(&server, vec![public_jwk(&key, "kid-a")]).await;
    let config = test_config(&server);
    let dir = tempfile::tempdir().expect("tmpdir");
    let auth = auth_with_cache(&config, &dir.path().join("cache.json"));
    auth.initialize()
        .await
        .expect("initialize best-effort, jamais d'erreur");
    let admin_token = encode_token(
        &key,
        "kid-a",
        json!({
            "sub": "root",
            "apps": {"mon-app": "admin"},
            "type": "user",
            "exp": Utc::now().timestamp() + 600,
            "iat": Utc::now().timestamp(),
            "jti": "t-admin",
            "roles": [],
        }),
    );
    (test_router(auth), admin_token)
}

#[tokio::test]
async fn test_valid_request_through_extractors() {
    let (app, token) = router_with_valid_token().await;
    let (status, body, _) = send_request(app, "/me", Some(&token)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "root");

    let (app, token) = router_with_valid_token().await;
    let (status, body, _) = send_request(app, "/admin", Some(&token)).await;
    assert_eq!(status, StatusCode::OK, "admin ≥ ADMIN requis : {body}");
    assert_eq!(body, "root");
}

#[tokio::test]
async fn test_missing_bearer_401_shape() {
    let (app, _) = router_with_valid_token().await;
    let (status, body, www) = send_request(app, "/me", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        detail_of(&body),
        json!({ "detail": "Token d'authentification requis" }),
        "parité auth.py:779 (HTTPBearer auto_error=False)"
    );
    assert!(www, "WWW-Authenticate: Bearer présent");

    // Bearer invalide (token illisible, sans kid) → 401 « Clé de signature
    // inconnue après rafraîchissement JWKS… » — MÊME chemin que Python
    // (kid lookup AVANT la vérification de signature, message identique).
    let (app, _) = router_with_valid_token().await;
    let (status, body, www) = send_request(app, "/me", Some("pas-un-jwt")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(
        detail_of(&body)["detail"]
            .as_str()
            .is_some_and(|d| d.starts_with("Clé de signature inconnue")),
        "détail parité Python attendu : {body}"
    );
    assert!(www);
}

#[tokio::test]
async fn test_expired_token_through_extractor() {
    let server = MockServer::start().await;
    let key = generate_key();
    mount_jwks(&server, vec![public_jwk(&key, "kid-a")]).await;
    let config = test_config(&server);
    let dir = tempfile::tempdir().expect("tmpdir");
    let auth = auth_with_cache(&config, &dir.path().join("cache.json"));
    auth.initialize()
        .await
        .expect("initialize best-effort, jamais d'erreur");
    let expired = encode_token(&key, "kid-a", claims(-120));
    let app = test_router(auth);
    let (status, body, _) = send_request(app, "/me", Some(&expired)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "expiré → 401 : {body}");
    assert_eq!(detail_of(&body), json!({ "detail": "Token expiré" }));
}

#[tokio::test]
async fn test_require_role_403_shape() {
    let server = MockServer::start().await;
    let key = generate_key();
    mount_jwks(&server, vec![public_jwk(&key, "kid-a")]).await;
    let config = test_config(&server);
    let dir = tempfile::tempdir().expect("tmpdir");
    let auth = auth_with_cache(&config, &dir.path().join("cache.json"));
    auth.initialize()
        .await
        .expect("initialize best-effort, jamais d'erreur");

    let viewer_token = encode_token(
        &key,
        "kid-a",
        json!({
            "sub": "visiteur",
            "apps": {"mon-app": "viewer"},
            "type": "user",
            "exp": Utc::now().timestamp() + 600,
            "iat": Utc::now().timestamp(),
            "jti": "t-viewer",
            "roles": [],
        }),
    );
    let app = test_router(auth);

    // HubUser seul (pas de gate) : viewer passe sur /me.
    let (status, body, _) = send_request(app.clone(), "/me", Some(&viewer_token)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "visiteur");

    // viewer < ADMIN requis → 403 parité auth.py:852.
    let (status, body, _) = send_request(app, "/admin", Some(&viewer_token)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        detail_of(&body),
        json!({ "detail": "Rôle insuffisant. Requis: admin, Actuel: viewer" })
    );
}
