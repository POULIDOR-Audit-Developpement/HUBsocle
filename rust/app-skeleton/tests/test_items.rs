// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

//! Tests du squelette `app-skeleton` — miroir EXACT du jeu canari
//! (7 tests, REFERENCE-APP-FINE.md §7) + gates auth réalignés G7.
//!
//! DIALECTE DE L'APP GÉNÉRÉE (vérité terrain INITIALISE v2 :
//! BACKEND_ROUTES_ITEMS / BACKEND_MIGRATION / App.jsx) — PAS le modèle démo
//! du socle :
//! - table `app_items` (id VARCHAR(36) uuid4, name, owner, created_at) ;
//! - require_role(USER) sur les 4 handlers (401 sans token = message auth
//!   hub-client réaligné G7 « Token d'authentification requis » ; 403
//!   rôle insuffisant = « Rôle insuffisant. Requis: user, Actuel: viewer ») ;
//! - liste = TABLEAU NU, cloisonnement owner total, ORDER created_at DESC ;
//! - garde ITEMS_MAX_NAME_LENGTH (Config, défaut 120) → 422 string ;
//!   name vide → 422 pydantic string_too_short (Field min_length 1) ;
//! - PAS de PUT ; messages byte-exact (« Item introuvable », « Action
//!   réservée au propriétaire », « Item supprimé »).
//!
//! Harness : RSA fixtures + wiremock (JWKS) + PostgreSQL réel jetable
//! (patterns hub-client ; skip gracieux sans `DATABASE_URL`). Le test
//! 2-sessions (deux Pools indépendants sur la même base) prouve le commit
//! explicite — chaque écriture est un statement sqlx unique auto-commité
//! AVANT la réponse (visible immédiatement par une session indépendante,
//! miroir « commit en dernière instruction du handler » Python).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::http::request::Request;
use axum::http::{header::AUTHORIZATION, StatusCode};
use axum::Router;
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

use app_skeleton::items::items_router;
use hub_client::app::create_router;
use hub_client::config::Config;
use hub_client::database::apply_migrations;
use hub_client::state::AppState;

// ---------------------------------------------------------------------------
// Harness — config, clés RSA/JWKS/tokens (patterns test_core_routes.rs)
// ---------------------------------------------------------------------------

fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// Config déterministe : Hub simulé (wiremock), POSTGRES_HOST non résolvable
/// (pool paresseux), APP_SOCLE_TARGET déclarée (test 1).
fn test_config(server: &MockServer) -> BTreeMap<String, String> {
    let uri = server.uri();
    let rest = uri.strip_prefix("http://").expect("uri http://");
    let (host, port) = rest.rsplit_once(':').expect("host:port");
    map(&[
        ("APP_SLUG", "mon-app"),
        ("APP_NAME", "Mon Application"),
        ("APP_SOCLE_TARGET", "2.36.1"),
        ("HUB_INTERNAL_HOST", host),
        ("HUB_API_PORT", port),
        ("HUB_HOST", "10.0.0.1"),
        ("APP_HOST", "10.0.0.42"),
        ("POSTGRES_HOST", "postgres.invalid"),
        ("API_PORT", "9045"),
        ("FRONTEND_PORT", "4250"),
    ])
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

fn token_for(key: &RsaPrivateKey, sub: &str, role: &str) -> String {
    let now = chrono::Utc::now().timestamp();
    encode_token(
        key,
        "kid-test",
        json!({
            "sub": sub,
            "apps": {"mon-app": role},
            "type": "user",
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

fn request(method: &str, uri: &str, token: Option<&str>, body: Option<Value>) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(token) = token {
        builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
    }
    match body {
        Some(value) => builder
            .header("content-type", "application/json")
            .body(Body::from(value.to_string()))
            .expect("requête JSON"),
        None => builder.body(Body::empty()).expect("requête"),
    }
}

/// State de test : JWKS servis par le serveur simulé, cache JWKS en tmpdir
/// (convention G3 : initialize peut écrire son cache — jamais dans le repo).
/// `cfg_map` permet d'abaisser des settings (ex. ITEMS_MAX_NAME_LENGTH).
async fn state_with_jwks(
    server: &MockServer,
    pool: PgPool,
    key: &RsaPrivateKey,
    cfg_map: BTreeMap<String, String>,
) -> Arc<AppState> {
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
    let cfg = Arc::new(Config::from_map(&cfg_map));
    let cache = tempfile::tempdir().expect("tmpdir").keep();
    let state = AppState::with_pool_and_jwks_cache(cfg, pool, cache.join("jwks.json"));
    state.auth.initialize().await.ok();
    state
}

/// Router complet du squelette (core + backup socle + items) — même
/// assemblage que main.rs.
fn skeleton_router(state: Arc<AppState>) -> Router {
    create_router(state.clone(), items_router(state))
}

// ---------------------------------------------------------------------------
// Harness DB — même base jetable que test_core_routes.rs
// ---------------------------------------------------------------------------

struct TestDb {
    url: String,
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

fn base_url() -> String {
    std::env::var("DATABASE_URL")
        .or_else(|_| std::env::var("HUB_TEST_DATABASE_URL"))
        .unwrap_or_default()
}

async fn setup_test_db() -> Option<TestDb> {
    let base = base_url();
    if base.is_empty() {
        eprintln!("⏭️ SKIP test items : DATABASE_URL absent");
        return None;
    }
    let admin = match PgPool::connect(&base).await {
        Ok(pool) => pool,
        Err(err) => {
            eprintln!("⏭️ SKIP test items : DATABASE_URL injoignable ({err})");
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
        eprintln!("⏭️ SKIP test items : CREATE DATABASE impossible ({err})");
        admin.close().await;
        return None;
    }
    admin.close().await;
    Some(TestDb {
        url: swap_dbname(&base, &name),
        name,
    })
}

/// Pool indépendant sur la MÊME base (test 2-sessions : un pool peut garder
/// une transaction ouverte invisible d'un pool distinct — l'écriture ne doit
/// être visible que si elle est COMMITée).
async fn fresh_pool(url: &str) -> PgPool {
    PgPool::connect(url).await.expect("pool indépendant")
}

/// Migrations de l'app (001 app_items) + crate socle (090+ outbox) — même
/// fusion de dossiers que run_lifespan.
async fn apply_app_migrations(pool: &PgPool) {
    let crate_migrations =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../hub-client/migrations");
    let app_migrations = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations");
    apply_migrations(pool, vec![crate_migrations, app_migrations])
        .await
        .expect("migrations app + crate");
}

async fn teardown_db(name: &str) {
    let admin = PgPool::connect(&swap_dbname(&base_url(), "postgres"))
        .await
        .expect("admin reconnect");
    let _ = sqlx::query(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"))
        .execute(&admin)
        .await;
    admin.close().await;
}

// ---------------------------------------------------------------------------
// Test 1 — health expose la version du socle (littéral)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_health_exposes_socle_version() {
    let server = MockServer::start().await;
    let cfg = Arc::new(Config::from_map(&test_config(&server)));
    let state = AppState::build(cfg).await.expect("assemblage AppState");
    let router = skeleton_router(state);

    let (status, body) = serve(router, request("GET", "/api/health", None, None)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "healthy");
    assert_eq!(
        body["socle_version"], "2.36.1",
        "socle_version = APP_SOCLE_TARGET (littéral déclaré)"
    );
}

// ---------------------------------------------------------------------------
// Test 2 — le 2-sessions : écriture COMMITée visible par un Pool indépendant
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_create_item_visible_by_independent_session() {
    let Some(db) = setup_test_db().await else {
        return;
    };
    let server = MockServer::start().await;
    let key = generate_key();

    // Pool A : sert le routeur (handlers). Pool B : lecture INDÉPENDANTE.
    let pool_a = fresh_pool(&db.url).await;
    apply_app_migrations(&pool_a).await;
    let state = state_with_jwks(&server, pool_a, &key, test_config(&server)).await;
    let router = skeleton_router(state.clone());

    let token = token_for(&key, "alice", "user");
    let (status, body) = serve(
        router,
        request(
            "POST",
            "/api/items",
            Some(&token),
            Some(json!({"name": "item 2-sessions"})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "POST 201 : {body}");

    // Pool B indépendant, lecture IMMÉDIATE sur app_items : l'écriture est
    // déjà COMMITée (aucune transaction pendante après la réponse — cœur
    // du test canari, preuve du « commit explicite » du dialecte généré).
    let pool_b = fresh_pool(&db.url).await;
    let row: (String, String) = sqlx::query_as("SELECT name, owner FROM app_items WHERE name = $1")
        .bind("item 2-sessions")
        .fetch_one(&pool_b)
        .await
        .expect("écriture visible depuis un pool indépendant");
    assert_eq!(row.0, "item 2-sessions");
    assert_eq!(row.1, "alice");

    pool_b.close().await;
    state.pool.close().await;
    teardown_db(&db.name).await;
}

// ---------------------------------------------------------------------------
// Test 3 — POST via l'API : 201 shape ItemResponse + visible en liste
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_create_item_via_api_201() {
    let Some(db) = setup_test_db().await else {
        return;
    };
    let server = MockServer::start().await;
    let key = generate_key();
    let pool = fresh_pool(&db.url).await;
    apply_app_migrations(&pool).await;
    let state = state_with_jwks(&server, pool, &key, test_config(&server)).await;
    let router = skeleton_router(state.clone());

    let token = token_for(&key, "alice", "user");
    let (status, body) = serve(
        router.clone(),
        request(
            "POST",
            "/api/items",
            Some(&token),
            Some(json!({"name": "Via API"})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    // Shape ItemResponse EXACTE (schemas.py canari) : 4 champs, id uuid4.
    let obj = body.as_object().expect("objet JSON");
    assert_eq!(
        obj.keys().collect::<Vec<_>>(),
        vec!["id", "name", "owner", "created_at"],
        "shape ItemResponse exacte : {body}"
    );
    assert_eq!(body["name"], "Via API");
    assert_eq!(body["owner"], "alice");
    assert_eq!(
        body["id"].as_str().unwrap().len(),
        36,
        "id VARCHAR(36) uuid4"
    );

    // Visible en liste (array nue).
    let (status, list) = serve(router, request("GET", "/api/items", Some(&token), None)).await;
    assert_eq!(status, StatusCode::OK);
    let items = list.as_array().expect("tableau nu");
    assert!(
        items.iter().any(|i| i["name"] == "Via API"),
        "item créé visible en liste : {list}"
    );

    state.pool.close().await;
    teardown_db(&db.name).await;
}

// ---------------------------------------------------------------------------
// Test 4 — cloisonnement owner sur la liste + ORDER created_at DESC
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_list_items_filtered_by_owner() {
    let Some(db) = setup_test_db().await else {
        return;
    };
    let server = MockServer::start().await;
    let key = generate_key();
    let pool = fresh_pool(&db.url).await;
    apply_app_migrations(&pool).await;
    let state = state_with_jwks(&server, pool, &key, test_config(&server)).await;
    let router = skeleton_router(state.clone());

    let alice = token_for(&key, "alice", "user");
    let bob = token_for(&key, "bob", "user");

    for (sub, name) in [("alice", "alice 1"), ("alice", "alice 2"), ("bob", "bob 1")] {
        let token = if sub == "alice" { &alice } else { &bob };
        let (status, body) = serve(
            router.clone(),
            request(
                "POST",
                "/api/items",
                Some(token),
                Some(json!({"name": name})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }

    // Cloisonnement TOTAL : alice ne voit que SES items (pas d'is_public —
    // dialecte app générée : les items d'autrui n'existent pas pour moi).
    let (_, list) = serve(
        router.clone(),
        request("GET", "/api/items", Some(&alice), None),
    )
    .await;
    let names: Vec<&str> = list
        .as_array()
        .expect("tableau nu")
        .iter()
        .filter_map(|i| i["name"].as_str())
        .collect();
    assert_eq!(names.len(), 2, "cloisonnement owner total : {list:?}");
    assert!(names.contains(&"alice 1") && names.contains(&"alice 2"));
    assert!(!names.contains(&"bob 1"), "l'item d'autrui ne fuit jamais");

    // Anonyme : 401 (require_role('user') sur TOUT le router — dialecte
    // canari), message auth hub-client réaligné G7.
    let (status, body) = serve(router.clone(), request("GET", "/api/items", None, None)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["detail"], "Token d'authentification requis");

    // ORDER created_at DESC : « alice 1 » reculée d'une heure → « alice 2 »
    // en tête (le lien created_at identique au même instant rend l'ordre
    // ambigu — on force l'écart par SQL pour pinner la clause ORDER BY).
    let pool_check = fresh_pool(&db.url).await;
    sqlx::query(
        "UPDATE app_items SET created_at = NOW() - INTERVAL '1 hour' WHERE name = 'alice 1'",
    )
    .execute(&pool_check)
    .await
    .expect("update created_at");
    pool_check.close().await;
    let (_, list) = serve(
        router.clone(),
        request("GET", "/api/items", Some(&alice), None),
    )
    .await;
    let names: Vec<&str> = list
        .as_array()
        .expect("tableau nu")
        .iter()
        .filter_map(|i| i["name"].as_str())
        .collect();
    assert_eq!(names, vec!["alice 2", "alice 1"], "ORDER created_at DESC");

    state.pool.close().await;
    teardown_db(&db.name).await;
}

// ---------------------------------------------------------------------------
// Test 5 — garde ITEMS_MAX_NAME_LENGTH (Config) → 422 string avec la limite
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_create_item_name_too_long_422() {
    let Some(db) = setup_test_db().await else {
        return;
    };
    let server = MockServer::start().await;
    let key = generate_key();

    // Config test : limite abaissée (5) — le message 422 doit contenir
    // CETTE valeur (lecture via Config extra).
    let mut cfg_map = test_config(&server);
    cfg_map.insert("ITEMS_MAX_NAME_LENGTH".to_string(), "5".to_string());

    let pool = fresh_pool(&db.url).await;
    apply_app_migrations(&pool).await;
    let state = state_with_jwks(&server, pool, &key, cfg_map).await;
    let router = skeleton_router(state.clone());

    let token = token_for(&key, "alice", "user");
    let (status, body) = serve(
        router.clone(),
        request(
            "POST",
            "/api/items",
            Some(&token),
            Some(json!({"name": "bien trop long"})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        body,
        json!({"detail": "Nom trop long : 14 caractères (maximum 5)"}),
        "message byte-exact du template (f-string Python) : {body}"
    );

    // Dans la limite → 201 (la garde ne rejette que l'excès).
    let (status, _) = serve(
        router.clone(),
        request(
            "POST",
            "/api/items",
            Some(&token),
            Some(json!({"name": "court"})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    // name VIDE → 422 shape pydantic (Field min_length=1, miroir canari).
    let (status, body) = serve(
        router,
        request(
            "POST",
            "/api/items",
            Some(&token),
            Some(json!({"name": ""})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        body,
        json!({"detail": [{
            "type": "string_too_short",
            "loc": ["body", "name"],
            "msg": "String should have at least 1 character",
            "input": "",
            "ctx": {"min_length": 1},
        }]}),
        "Field(name, min_length=1) → shape pydantic v2 : {body}"
    );

    state.pool.close().await;
    teardown_db(&db.name).await;
}

// ---------------------------------------------------------------------------
// Test 6 — GET {id} : 404 « Item introuvable » + 403 « Action réservée »
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_get_unknown_item_404() {
    let Some(db) = setup_test_db().await else {
        return;
    };
    let server = MockServer::start().await;
    let key = generate_key();
    let pool = fresh_pool(&db.url).await;
    apply_app_migrations(&pool).await;
    let state = state_with_jwks(&server, pool, &key, test_config(&server)).await;
    let router = skeleton_router(state.clone());

    let alice = token_for(&key, "alice", "user");
    let bob = token_for(&key, "bob", "user");

    // Item absent : 404 « Item introuvable » (byte-exact canari) — un id
    // non-uuid répond pareil (item_id: str côté Python, pas de parse).
    for id in ["00000000-0000-0000-0000-000000000000", "pas-un-uuid"] {
        let uri = format!("/api/items/{id}");
        let (status, body) = serve(router.clone(), request("GET", &uri, Some(&alice), None)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{id}");
        assert_eq!(body, json!({"detail": "Item introuvable"}), "{id}");
    }

    // Item d'autrui : 403 « Action réservée au propriétaire » (byte-exact
    // _get_owned_item — le détail d'autrui ne fuit pas son contenu).
    let (status, created) = serve(
        router.clone(),
        request(
            "POST",
            "/api/items",
            Some(&alice),
            Some(json!({"name": "secret alice"})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let uri = format!("/api/items/{}", created["id"].as_str().unwrap());
    let (status, body) = serve(router.clone(), request("GET", &uri, Some(&bob), None)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body, json!({"detail": "Action réservée au propriétaire"}));

    // Owner → 200.
    let (status, _) = serve(router, request("GET", &uri, Some(&alice), None)).await;
    assert_eq!(status, StatusCode::OK);

    state.pool.close().await;
    teardown_db(&db.name).await;
}

// ---------------------------------------------------------------------------
// Test 7 — DELETE 200 {message} puis 404 (+ 403 autrui, _get_owned_item)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_delete_item_then_404() {
    let Some(db) = setup_test_db().await else {
        return;
    };
    let server = MockServer::start().await;
    let key = generate_key();
    let pool = fresh_pool(&db.url).await;
    apply_app_migrations(&pool).await;
    let state = state_with_jwks(&server, pool, &key, test_config(&server)).await;
    let router = skeleton_router(state.clone());

    let alice = token_for(&key, "alice", "user");
    let bob = token_for(&key, "bob", "user");

    let (status, body) = serve(
        router.clone(),
        request(
            "POST",
            "/api/items",
            Some(&alice),
            Some(json!({"name": "à supprimer"})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = body["id"].as_str().expect("id").to_string();
    let uri = format!("/api/items/{id}");

    // DELETE par autrui → 403 (même helper _get_owned_item).
    let (status, body) = serve(router.clone(), request("DELETE", &uri, Some(&bob), None)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body, json!({"detail": "Action réservée au propriétaire"}));

    // DELETE par le propriétaire → 200 {message} EXACT (MessageResponse
    // canari : message seul, PAS de champ detail).
    let (status, body) = serve(router.clone(), request("DELETE", &uri, Some(&alice), None)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({"message": "Item supprimé"}),
        "body exact : {body}"
    );

    // GET ensuite → 404 « Item introuvable ».
    let (status, body) = serve(router, request("GET", &uri, Some(&alice), None)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["detail"], "Item introuvable");

    state.pool.close().await;
    teardown_db(&db.name).await;
}

// ---------------------------------------------------------------------------
// Gates auth réalignés G7 — 401 sans token sur les 4 endpoints + 403 viewer
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_requires_auth_401_on_all_endpoints() {
    let server = MockServer::start().await;
    let key = generate_key();
    let pool =
        hub_client::database::connect_lazy(&Arc::new(Config::from_map(&test_config(&server))));
    let state = state_with_jwks(&server, pool, &key, test_config(&server)).await;
    let router = skeleton_router(state.clone());

    // Aucun DB requis : le gate require_role répond AVANT tout accès SQL.
    let cases = [
        ("GET", "/api/items"),
        ("POST", "/api/items"),
        ("GET", "/api/items/00000000-0000-0000-0000-000000000000"),
        ("DELETE", "/api/items/00000000-0000-0000-0000-000000000000"),
    ];
    for (method, uri) in cases {
        let (status, body) = serve(
            router.clone(),
            request(
                method,
                uri,
                None,
                if method == "POST" {
                    Some(json!({"name": "x"}))
                } else {
                    None
                },
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
        assert_eq!(
            body["detail"], "Token d'authentification requis",
            "{method} {uri} — message hub-client réaligné G7"
        );
    }

    state.pool.close().await;
}

#[tokio::test]
async fn test_viewer_role_403() {
    let server = MockServer::start().await;
    let key = generate_key();
    let pool =
        hub_client::database::connect_lazy(&Arc::new(Config::from_map(&test_config(&server))));
    let state = state_with_jwks(&server, pool, &key, test_config(&server)).await;
    let router = skeleton_router(state.clone());

    // Rôle viewer < user requis : 403 « Rôle insuffisant. Requis: user,
    // Actuel: viewer » (format exact auth.py:848-853, réaligné G7).
    let viewer = token_for(&key, "viewer1", "viewer");
    let (status, body) = serve(
        router.clone(),
        request("GET", "/api/items", Some(&viewer), None),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        body,
        json!({"detail": "Rôle insuffisant. Requis: user, Actuel: viewer"}),
    );

    // POST même gate.
    let (status, body) = serve(
        router,
        request(
            "POST",
            "/api/items",
            Some(&viewer),
            Some(json!({"name": "x"})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        body["detail"],
        "Rôle insuffisant. Requis: user, Actuel: viewer"
    );

    state.pool.close().await;
}
