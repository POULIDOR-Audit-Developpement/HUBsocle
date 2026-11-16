// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

//! Tests du squelette `app-skeleton` — miroir EXACT des 7 tests canari
//! (`docs/REFERENCE-APP-FINE.md` §7, canari `canary-socle`) :
//!
//! 1. `test_health_exposes_socle_version` — health 200, `socle_version`.
//! 2. `test_create_item_visible_by_independent_session` — **2-sessions** :
//!    le POST passe par un Pool A, la lecture immédiate par un Pool B
//!    indépendant sur la MÊME base → écriture visible (preuve du commit
//!    sans transaction pendante — miroir du test 2-sessions canari ; la
//!    règle « jamais `:memory:` » SQLite devient « deux pools distincts »,
//!    un pool sqlx peut garder une transaction ouverte invisible de l'autre).
//! 3. `test_create_item_via_api_201` — POST 201 + visible en liste.
//! 4. `test_list_items_filtered_by_owner` — cloisonnement owner.
//! 5. `test_create_item_name_too_long_422` — garde `ITEMS_MAX_NAME_LENGTH`
//!    lue via Config → 422, message contenant la limite.
//! 6. `test_get_unknown_item_404` — 404 propre.
//! 7. `test_delete_item_then_404` — DELETE 200 puis GET 404.
//!
//! Harness : RSA fixtures + wiremock (JWKS) + PostgreSQL réel jetable
//! (patterns des tests hub-client ; skip gracieux sans `DATABASE_URL`).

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
/// (build() → pool paresseux), APP_SOCLE_TARGET déclarée (test 1).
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

/// Router complet du squelette (core + backup socle + items démo) — même
/// assemblage que main.rs.
fn skeleton_router(state: Arc<AppState>) -> Router {
    create_router(state.clone(), items_router(state))
}

// ---------------------------------------------------------------------------
// Harness DB — même base jetable que test_core_routes.rs
// ---------------------------------------------------------------------------

struct TestDb {
    admin: PgPool,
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

async fn setup_test_db() -> Option<TestDb> {
    let base = std::env::var("DATABASE_URL")
        .or_else(|_| std::env::var("HUB_TEST_DATABASE_URL"))
        .ok()
        .filter(|u| !u.is_empty())?;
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
        return None;
    }
    let url = swap_dbname(&base, &name);
    Some(TestDb { admin, url, name })
}

/// Migrations de l'app (001 items) + crate socle (090+ outbox) — même
/// fusion de dossiers que run_lifespan.
async fn apply_app_migrations(pool: &PgPool) {
    let crate_migrations =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../hub-client/migrations");
    let app_migrations = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations");
    apply_migrations(pool, vec![crate_migrations, app_migrations])
        .await
        .expect("migrations app + crate");
}

impl TestDb {
    /// Pool indépendant sur la MÊME base (test 2-sessions : un pool peut
    /// garder une transaction ouverte invisible d'un pool distinct —
    /// l'écriture ne doit être visible que si elle est COMMITée).
    async fn fresh_pool(&self) -> PgPool {
        PgPool::connect(&self.url).await.expect("pool indépendant")
    }

    async fn teardown(self) {
        self.admin.close().await;
        // Les pools de test sont fermés par leurs tests (close() du pool
        // injecté à stop_lifespan-equivalent) ; le DROP reste FORCÉ.
        let admin = PgPool::connect(&swap_dbname(
            &std::env::var("DATABASE_URL")
                .or_else(|_| std::env::var("HUB_TEST_DATABASE_URL"))
                .unwrap_or_default(),
            "postgres",
        ))
        .await
        .expect("admin reconnect");
        let _ = sqlx::query(&format!(
            "DROP DATABASE IF EXISTS {} WITH (FORCE)",
            self.name
        ))
        .execute(&admin)
        .await;
        admin.close().await;
    }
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
// Test 2 — le 2-sessions : écriture du Pool A visible par le Pool B
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_create_item_visible_by_independent_session() {
    let Some(db) = setup_test_db().await else {
        return;
    };
    let server = MockServer::start().await;
    let key = generate_key();

    // Pool A : sert le routeur (handlers). Pool B : lecture INDÉPENDANTE.
    let pool_a = db.fresh_pool().await;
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
            Some(json!({"title": "item 2-sessions", "is_public": false})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "POST 201 : {body}");

    // Pool B indépendant, lecture IMMÉDIATE : l'écriture est déjà COMMITée
    // (aucune transaction pendante après la réponse — cœur du test canari).
    let pool_b = db.fresh_pool().await;
    let row: (String, String) = sqlx::query_as("SELECT title, owner FROM items WHERE title = $1")
        .bind("item 2-sessions")
        .fetch_one(&pool_b)
        .await
        .expect("écriture visible depuis un pool indépendant");
    assert_eq!(row.0, "item 2-sessions");
    assert_eq!(row.1, "alice");

    pool_b.close().await;
    state.pool.close().await;
    db.teardown().await;
}

// ---------------------------------------------------------------------------
// Test 3 — POST via l'API : 201 + visible en liste
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_create_item_via_api_201() {
    let Some(db) = setup_test_db().await else {
        return;
    };
    let server = MockServer::start().await;
    let key = generate_key();
    let pool = db.fresh_pool().await;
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
            Some(json!({"title": "Via API", "description": "desc", "is_public": true})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["title"], "Via API");
    assert_eq!(body["owner"], "alice");
    assert_eq!(body["is_public"], true);
    assert_eq!(body["description"], "desc");
    assert!(body["id"].is_i64(), "id entier (miroir socle)");
    assert!(body["created_at"].is_string());
    assert!(body["updated_at"].is_string());

    // Visible en liste du même owner (publics + siens) — shape
    // PaginatedResponse (miroir hub_socle.routes.items, ruling fix round 1).
    let (status, list) = serve(router, request("GET", "/api/items", Some(&token), None)).await;
    assert_eq!(status, StatusCode::OK);
    let items = list["items"].as_array().expect("liste d'items");
    assert!(
        items.iter().any(|i| i["title"] == "Via API"),
        "item créé visible en liste : {list}"
    );

    state.pool.close().await;
    db.teardown().await;
}

// ---------------------------------------------------------------------------
// Test 4 — cloisonnement owner sur la liste
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_list_items_filtered_by_owner() {
    let Some(db) = setup_test_db().await else {
        return;
    };
    let server = MockServer::start().await;
    let key = generate_key();
    let pool = db.fresh_pool().await;
    apply_app_migrations(&pool).await;
    let state = state_with_jwks(&server, pool, &key, test_config(&server)).await;
    let router = skeleton_router(state.clone());

    let alice = token_for(&key, "alice", "user");
    let bob = token_for(&key, "bob", "user");

    // alice : un item privé + un public.
    for payload in [
        json!({"title": "alice privé", "is_public": false}),
        json!({"title": "alice public", "is_public": true}),
    ] {
        let (status, body) = serve(
            router.clone(),
            request("POST", "/api/items", Some(&alice), Some(payload)),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    // bob : un item privé.
    let (status, _) = serve(
        router.clone(),
        request(
            "POST",
            "/api/items",
            Some(&bob),
            Some(json!({"title": "bob privé", "is_public": false})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    // Liste alice : publics + SIENS seulement (cloisonnement owner == sub).
    let (_, list) = serve(
        router.clone(),
        request("GET", "/api/items", Some(&alice), None),
    )
    .await;
    let titles: Vec<&str> = list["items"]
        .as_array()
        .expect("liste")
        .iter()
        .filter_map(|i| i["title"].as_str())
        .collect();
    assert!(titles.contains(&"alice privé"), "{titles:?}");
    assert!(titles.contains(&"alice public"), "{titles:?}");
    assert!(
        !titles.contains(&"bob privé"),
        "l'item privé d'autrui ne fuit jamais : {titles:?}"
    );

    // Anonyme : publics uniquement.
    let (_, list) = serve(router.clone(), request("GET", "/api/items", None, None)).await;
    let titles: Vec<&str> = list["items"]
        .as_array()
        .expect("liste")
        .iter()
        .filter_map(|i| i["title"].as_str())
        .collect();
    assert_eq!(titles, vec!["alice public"], "anon = publics seuls");

    // Admin : tout.
    let admin = token_for(&key, "boss", "admin");
    let (_, list) = serve(router, request("GET", "/api/items", Some(&admin), None)).await;
    let titles: Vec<&str> = list["items"]
        .as_array()
        .expect("liste")
        .iter()
        .filter_map(|i| i["title"].as_str())
        .collect();
    assert!(
        titles.contains(&"alice privé"),
        "admin voit tout : {titles:?}"
    );
    assert!(
        titles.contains(&"bob privé"),
        "admin voit tout : {titles:?}"
    );

    state.pool.close().await;
    db.teardown().await;
}

// ---------------------------------------------------------------------------
// Fix round 1 I-3 — shape PaginatedResponse (miroir hub_socle.routes.items)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_list_shape_paginated_response() {
    let Some(db) = setup_test_db().await else {
        return;
    };
    let server = MockServer::start().await;
    let key = generate_key();
    let pool = db.fresh_pool().await;
    apply_app_migrations(&pool).await;
    let state = state_with_jwks(&server, pool, &key, test_config(&server)).await;
    let router = skeleton_router(state.clone());

    let alice = token_for(&key, "alice", "user");
    for n in 1..=3 {
        let (status, _) = serve(
            router.clone(),
            request(
                "POST",
                "/api/items",
                Some(&alice),
                Some(json!({"title": format!("item {n}"), "is_public": true})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
    }

    // Shape EXACTE PaginatedResponse (schemas_core.py:96-102) : 5 champs.
    let (status, body) = serve(
        router.clone(),
        request("GET", "/api/items?page=1&per_page=2", None, None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let obj = body.as_object().expect("objet paginé");
    assert_eq!(
        obj.keys().collect::<Vec<_>>(),
        vec!["items", "total", "page", "per_page", "pages"],
        "shape PaginatedResponse exacte : {obj:?}"
    );
    assert_eq!(body["total"], 3);
    assert_eq!(body["page"], 1);
    assert_eq!(body["per_page"], 2);
    // pages = ceil(total/per_page) = (3+2-1)/2 = 2 (parité (total+per_page-1)//per_page).
    assert_eq!(body["pages"], 2);
    assert_eq!(body["items"].as_array().unwrap().len(), 2);

    // Dernière page : 1 item restant, total/pages invariants.
    let (status, body) = serve(
        router.clone(),
        request("GET", "/api/items?page=2&per_page=2", None, None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["total"], 3);
    assert_eq!(body["page"], 2);
    assert_eq!(body["pages"], 2);
    assert_eq!(body["items"].as_array().unwrap().len(), 1);

    // Sans paramètres : défauts 1/20 (Query(1, ge=1) / Query(20, ge=1, le=100)).
    let (status, body) = serve(router, request("GET", "/api/items", None, None)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["page"], 1);
    assert_eq!(body["per_page"], 20);
    assert_eq!(body["pages"], 1, "ceil(3/20) = 1");

    state.pool.close().await;
    db.teardown().await;
}

// ---------------------------------------------------------------------------
// Fix round 1 I-2 — Query hors bornes → 422 shape FastAPI (jamais de clamp)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_list_query_validation_422() {
    let Some(db) = setup_test_db().await else {
        return;
    };
    let server = MockServer::start().await;
    let key = generate_key();
    let pool = db.fresh_pool().await;
    apply_app_migrations(&pool).await;
    let state = state_with_jwks(&server, pool, &key, test_config(&server)).await;
    let router = skeleton_router(state.clone());

    // page=0 (Query ge=1) : 422, shape pydantic v2 exacte (ground truth
    // FastAPI : input string brut, ctx inclus, loc ["query", <champ>]).
    let (status, body) = serve(
        router.clone(),
        request("GET", "/api/items?page=0", None, None),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        body,
        json!({"detail": [{
            "type": "greater_than_equal",
            "loc": ["query", "page"],
            "msg": "Input should be greater than or equal to 1",
            "input": "0",
            "ctx": {"ge": 1},
        }]}),
        "page=0 → 422 FastAPI exact : {body}"
    );

    // per_page=500 (Query le=100).
    let (status, body) = serve(
        router.clone(),
        request("GET", "/api/items?per_page=500", None, None),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        body,
        json!({"detail": [{
            "type": "less_than_equal",
            "loc": ["query", "per_page"],
            "msg": "Input should be less than or equal to 100",
            "input": "500",
            "ctx": {"le": 100},
        }]}),
    );

    // per_page=0 (ge=1).
    let (status, body) = serve(
        router.clone(),
        request("GET", "/api/items?per_page=0", None, None),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        body["detail"][0],
        json!({
            "type": "greater_than_equal",
            "loc": ["query", "per_page"],
            "msg": "Input should be greater than or equal to 1",
            "input": "0",
            "ctx": {"ge": 1},
        }),
    );

    // page non entière : int_parsing (miroir FastAPI, input string, sans ctx).
    let (status, body) = serve(
        router.clone(),
        request("GET", "/api/items?page=abc", None, None),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        body["detail"][0],
        json!({
            "type": "int_parsing",
            "loc": ["query", "page"],
            "msg": "Input should be a valid integer, unable to parse string as an integer",
            "input": "abc",
        }),
    );

    // Erreurs multiples : les DEUX champs (ordre pydantic : page puis per_page).
    let (status, body) = serve(
        router.clone(),
        request("GET", "/api/items?page=0&per_page=500", None, None),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let errors = body["detail"].as_array().expect("detail array");
    assert_eq!(errors.len(), 2, "erreurs cumulées : {body}");
    assert_eq!(errors[0]["loc"][1], "page");
    assert_eq!(errors[1]["loc"][1], "per_page");

    // Valeurs valides en bord : page=1, per_page=1 et per_page=100 → 200.
    for query in ["page=1", "per_page=1", "per_page=100"] {
        let (status, _) = serve(
            router.clone(),
            request("GET", &format!("/api/items?{query}"), None, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{query}");
    }

    state.pool.close().await;
    db.teardown().await;
}

// ---------------------------------------------------------------------------
// T13 — id de path non numérique → 422 shape pydantic (parité FastAPI
// `item_id: int`), JAMAIS un 404 (divergence arbitrée G7)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_get_item_non_numeric_id_422() {
    let Some(db) = setup_test_db().await else {
        return;
    };
    let server = MockServer::start().await;
    let key = generate_key();
    let pool = db.fresh_pool().await;
    apply_app_migrations(&pool).await;
    let state = state_with_jwks(&server, pool, &key, test_config(&server)).await;
    let router = skeleton_router(state.clone());

    // GET / PUT (body valide — sinon le rejet Json axum masque le parse
    // path) / DELETE : la shape 422 pydantic est servie à chaque fois.
    let (status, body) = serve(router.clone(), request("GET", "/api/items/abc", None, None)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        body["detail"][0],
        json!({
            "type": "int_parsing",
            "loc": ["path", "item_id"],
            "msg": "Input should be a valid integer, unable to parse string as an integer",
            "input": "abc",
        }),
        "shape pydantic path exacte (GET)"
    );

    let put_body = Some(json!({"title": "x"}));
    let (status, body) = serve(
        router.clone(),
        request(
            "PUT",
            "/api/items/abc",
            Some(&token_for(&key, "alice", "user")),
            put_body,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["detail"][0]["loc"], json!(["path", "item_id"]));

    let (status, body) = serve(
        router,
        request(
            "DELETE",
            "/api/items/abc",
            Some(&token_for(&key, "alice", "user")),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["detail"][0]["type"], "int_parsing");

    state.pool.close().await;
    db.teardown().await;
}

// ---------------------------------------------------------------------------
// Test 5 — garde ITEMS_MAX_NAME_LENGTH (Config) → 422 avec la limite
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_create_item_name_too_long_422() {
    let Some(db) = setup_test_db().await else {
        return;
    };
    let server = MockServer::start().await;
    let key = generate_key();

    // Config test : limite abaissée (5) — prouve la lecture via Config
    // (le message 422 doit contenir CETTE valeur).
    let mut cfg_map = test_config(&server);
    cfg_map.insert("ITEMS_MAX_NAME_LENGTH".to_string(), "5".to_string());
    assert_eq!(
        Config::from_map(&cfg_map).items_max_name_length,
        5,
        "Config extra lue"
    );

    let pool = db.fresh_pool().await;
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
            Some(json!({"title": "bien trop long"})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let detail = body["detail"].as_str().expect("detail texte");
    assert!(
        detail.contains('5'),
        "le message contient la limite Config : {detail}"
    );
    assert!(
        detail.contains("trop long"),
        "miroir canari « Nom trop long » : {detail}"
    );

    // Dans la limite → 201 (la garde ne rejette que l'excès).
    let (status, _) = serve(
        router,
        request(
            "POST",
            "/api/items",
            Some(&token),
            Some(json!({"title": "court"})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    state.pool.close().await;
    db.teardown().await;
}

// ---------------------------------------------------------------------------
// Test 6 — GET {id} inconnu : 404 propre
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_get_unknown_item_404() {
    let Some(db) = setup_test_db().await else {
        return;
    };
    let server = MockServer::start().await;
    let key = generate_key();
    let pool = db.fresh_pool().await;
    apply_app_migrations(&pool).await;
    let state = state_with_jwks(&server, pool, &key, test_config(&server)).await;
    let router = skeleton_router(state.clone());

    let token = token_for(&key, "alice", "user");
    let (status, body) = serve(
        router,
        request("GET", "/api/items/999999", Some(&token), None),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        body["detail"], "Item non trouvé",
        "message socle exact (M-2)"
    );

    state.pool.close().await;
    db.teardown().await;
}

// ---------------------------------------------------------------------------
// Test 7 — DELETE 200 {message} puis GET 404
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_delete_item_then_404() {
    let Some(db) = setup_test_db().await else {
        return;
    };
    let server = MockServer::start().await;
    let key = generate_key();
    let pool = db.fresh_pool().await;
    apply_app_migrations(&pool).await;
    let state = state_with_jwks(&server, pool, &key, test_config(&server)).await;
    let router = skeleton_router(state.clone());

    let alice = token_for(&key, "alice", "user");
    let (status, body) = serve(
        router.clone(),
        request(
            "POST",
            "/api/items",
            Some(&alice),
            Some(json!({"title": "à supprimer"})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = body["id"].as_i64().expect("id");

    // DELETE par le propriétaire → 200 {message, detail} (shape
    // MessageResponse socle, routes/items.py:188 — fix round 1).
    let uri = format!("/api/items/{id}");
    let (status, body) = serve(router.clone(), request("DELETE", &uri, Some(&alice), None)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({
            "message": "Item supprimé",
            "detail": format!("Item #{id} supprimé avec succès"),
        }),
        "shape MessageResponse socle exacte : {body}"
    );

    // GET ensuite → 404 (message socle).
    let (status, body) = serve(router, request("GET", &uri, Some(&alice), None)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["detail"], "Item non trouvé");

    state.pool.close().await;
    db.teardown().await;
}

// ---------------------------------------------------------------------------
// Fix round 1 M-2 — GET {id} : 404 manquant, 401 anon / 403 autrui (privé)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_get_item_access_parity() {
    let Some(db) = setup_test_db().await else {
        return;
    };
    let server = MockServer::start().await;
    let key = generate_key();
    let pool = db.fresh_pool().await;
    apply_app_migrations(&pool).await;
    let state = state_with_jwks(&server, pool, &key, test_config(&server)).await;
    let router = skeleton_router(state.clone());

    let alice = token_for(&key, "alice", "user");
    let bob = token_for(&key, "bob", "user");
    let boss = token_for(&key, "boss", "admin");

    // Item PRIVÉ d'alice.
    let (status, body) = serve(
        router.clone(),
        request(
            "POST",
            "/api/items",
            Some(&alice),
            Some(json!({"title": "privé alice", "is_public": false})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let private_id = body["id"].as_i64().expect("id");

    // Anon → 401 « Authentification requise » (parité routes/items.py:117).
    let uri = format!("/api/items/{private_id}");
    let (status, body) = serve(router.clone(), request("GET", &uri, None, None)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["detail"], "Authentification requise");

    // Token INVALIDE → traité anonyme (parité get_optional_user) → 401.
    let (status, body) = serve(
        router.clone(),
        request("GET", &uri, Some("token-invalide-signé-nulle-part"), None),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["detail"], "Authentification requise");

    // Autrui authentifié → 403 « Accès non autorisé » (routes/items.py:119).
    let (status, body) = serve(router.clone(), request("GET", &uri, Some(&bob), None)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["detail"], "Accès non autorisé");

    // Owner → 200. Admin → 200.
    let (status, _) = serve(router.clone(), request("GET", &uri, Some(&alice), None)).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = serve(router.clone(), request("GET", &uri, Some(&boss), None)).await;
    assert_eq!(status, StatusCode::OK);

    // Item PUBLIC : anon → 200 (aucun gate sur les publics).
    let (status, _) = serve(
        router.clone(),
        request(
            "POST",
            "/api/items",
            Some(&alice),
            Some(json!({"title": "public alice", "is_public": true})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (_, list) = serve(router.clone(), request("GET", "/api/items", None, None)).await;
    let public_items = list["items"].as_array().expect("liste");
    assert_eq!(public_items.len(), 1, "anon ne voit que le public : {list}");
    let public_uri = format!("/api/items/{}", public_items[0]["id"]);
    let (status, _) = serve(router.clone(), request("GET", &public_uri, None, None)).await;
    assert_eq!(status, StatusCode::OK, "public visible anonymement");

    state.pool.close().await;
    db.teardown().await;
}

// ---------------------------------------------------------------------------
// Fix round 1 M-1 — PUT champ par champ (exclude_unset : null explicite →
// NULL, absent → conservé) + messages 403 par endpoint
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_put_fields_by_presence() {
    let Some(db) = setup_test_db().await else {
        return;
    };
    let server = MockServer::start().await;
    let key = generate_key();
    let pool = db.fresh_pool().await;
    apply_app_migrations(&pool).await;
    let state = state_with_jwks(&server, pool, &key, test_config(&server)).await;
    let router = skeleton_router(state.clone());

    let alice = token_for(&key, "alice", "user");
    let bob = token_for(&key, "bob", "user");
    let boss = token_for(&key, "boss", "admin");

    let (status, body) = serve(
        router.clone(),
        request(
            "POST",
            "/api/items",
            Some(&alice),
            Some(json!({"title": "original", "description": "desc", "is_public": false})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = body["id"].as_i64().expect("id");
    let uri = format!("/api/items/{id}");

    // Null EXPLICITE sur description → NULL (parité exclude_unset, M-1).
    let (status, body) = serve(
        router.clone(),
        request(
            "PUT",
            &uri,
            Some(&alice),
            Some(json!({"description": null})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["description"], Value::Null, "null explicite → NULL");
    assert_eq!(body["title"], "original", "champ absent → conservé");

    // PUT partiel {"title"} : description conservée (absente du payload).
    let (status, body) = serve(
        router.clone(),
        request("PUT", &uri, Some(&alice), Some(json!({"title": "renommé"}))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["title"], "renommé");
    assert_eq!(body["description"], Value::Null, "absent → inchangé");
    assert_eq!(body["is_public"], false, "absent → inchangé");

    // Re-positionner puis remplacer.
    let (status, body) = serve(
        router.clone(),
        request(
            "PUT",
            &uri,
            Some(&alice),
            Some(json!({"description": "retour"})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["description"], "retour");
    assert_eq!(body["title"], "renommé");

    // PUT vide : aucun champ fourni → item inchangé (200, pas d'erreur).
    let (status, body) = serve(
        router.clone(),
        request("PUT", &uri, Some(&alice), Some(json!({}))),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["title"], "renommé");
    assert_eq!(body["description"], "retour");

    // 403 autrui : messages socle PAR endpoint (routes/items.py:144/180).
    let (status, body) = serve(
        router.clone(),
        request("PUT", &uri, Some(&bob), Some(json!({"title": "pirate"}))),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["detail"], "Seul le propriétaire peut modifier");

    let (status, body) = serve(router.clone(), request("DELETE", &uri, Some(&bob), None)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["detail"], "Seul le propriétaire peut supprimer");

    // null explicite sur colonne NOT NULL (title/is_public) → 500 : quirk
    // socle fidèle (setattr(None) → IntegrityError en Python). L'item
    // survit (aucune écriture partielle).
    for payload in [json!({"title": null}), json!({"is_public": null})] {
        let (status, _) = serve(
            router.clone(),
            request("PUT", &uri, Some(&alice), Some(payload.clone())),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{payload}");
    }
    let (status, body) = serve(router.clone(), request("GET", &uri, Some(&alice), None)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["title"], "renommé");

    // Admin : PUT autorisé (owner|admin).
    let (status, body) = serve(
        router.clone(),
        request(
            "PUT",
            &uri,
            Some(&boss),
            Some(json!({"title": "admin renomme"})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["title"], "admin renomme");

    state.pool.close().await;
    db.teardown().await;
}

// ---------------------------------------------------------------------------
// Ledger G7 « PUT no-op updated_at » — des valeurs fournies IDENTIQUES ne
// déclenchent aucune écriture (parité SQLAlchemy : setattr identique n'est
// pas dirty) : updated_at intact.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_put_same_value_noop_updated_at() {
    let Some(db) = setup_test_db().await else {
        return;
    };
    let server = MockServer::start().await;
    let key = generate_key();
    let pool = db.fresh_pool().await;
    apply_app_migrations(&pool).await;
    let state = state_with_jwks(&server, pool, &key, test_config(&server)).await;
    let router = skeleton_router(state.clone());

    let alice = token_for(&key, "alice", "user");
    let (status, body) = serve(
        router.clone(),
        request(
            "POST",
            "/api/items",
            Some(&alice),
            Some(json!({"title": "stable", "description": Value::Null, "is_public": true})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let uri = format!("/api/items/{}", body["id"].as_i64().expect("id"));
    let updated_before = body["updated_at"].as_str().expect("updated_at");

    // Chaque PUT ci-dessous ne CHANGE rien : title identique, description
    // null sur NULL déjà en base, is_public identique.
    for payload in [
        json!({"title": "stable"}),
        json!({"description": Value::Null}),
        json!({"is_public": true}),
        json!({}),
    ] {
        let (status, body) = serve(
            router.clone(),
            request("PUT", &uri, Some(&alice), Some(payload.clone())),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{payload}: {body}");
        assert_eq!(
            body["updated_at"].as_str().expect("updated_at"),
            updated_before,
            "PUT no-op {payload} : updated_at NE doit PAS bouger"
        );
    }

    // Preuve inverse : un vrai changement bouscule updated_at.
    let (status, body) = serve(
        router,
        request("PUT", &uri, Some(&alice), Some(json!({"title": "changé"}))),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_ne!(
        body["updated_at"].as_str().expect("updated_at"),
        updated_before,
        "un changement réel bump updated_at"
    );

    state.pool.close().await;
    db.teardown().await;
}

// ---------------------------------------------------------------------------
// Ledger G7 « title min_length=1 / max_length=255 » — contraintes pydantic
// ItemBase servies en 422 array shape v2 (avant la garde ITEMS_MAX).
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_title_pydantic_constraints_422() {
    let Some(db) = setup_test_db().await else {
        return;
    };
    let server = MockServer::start().await;
    let key = generate_key();
    let pool = db.fresh_pool().await;
    apply_app_migrations(&pool).await;
    let state = state_with_jwks(&server, pool, &key, test_config(&server)).await;
    let router = skeleton_router(state.clone());

    let alice = token_for(&key, "alice", "user");
    let long_title = "x".repeat(256);

    // Titre vide → string_too_short (loc body/title, ctx min_length 1).
    let (status, body) = serve(
        router.clone(),
        request(
            "POST",
            "/api/items",
            Some(&alice),
            Some(json!({"title": ""})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        body["detail"][0],
        json!({
            "type": "string_too_short",
            "loc": ["body", "title"],
            "msg": "String should have at least 1 character",
            "input": "",
            "ctx": {"min_length": 1},
        }),
        "shape pydantic v2 string_too_short"
    );

    // Titre 256 → string_too_long (ctx max_length 255) — AVANT la garde
    // ITEMS_MAX (l'ordre Python est validation pydantic puis handler).
    let (status, body) = serve(
        router.clone(),
        request(
            "POST",
            "/api/items",
            Some(&alice),
            Some(json!({"title": long_title})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["detail"][0]["type"], "string_too_long");
    assert_eq!(body["detail"][0]["loc"], json!(["body", "title"]));
    assert_eq!(body["detail"][0]["ctx"], json!({"max_length": 255}));

    // Mêmes contraintes sur le PUT (titre fourni).
    let (status, _) = serve(
        router,
        request(
            "PUT",
            "/api/items/1",
            Some(&alice),
            Some(json!({"title": ""})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    state.pool.close().await;
    db.teardown().await;
}
