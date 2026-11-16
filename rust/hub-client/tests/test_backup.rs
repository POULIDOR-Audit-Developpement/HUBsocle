// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

//! Tests backup/restore FORMAT COFFRE 3.0 ↔ socle Python
//! (`hub_socle/routes/backup.py`) via tower oneshot + PostgreSQL réel :
//! - estimate (400 B/ligne, 10 MB/s, format human) ;
//! - ZIP structure (data.json {metadata, data}, checksum SHA-256) ;
//! - markers __type__ datetime/date/decimal/bytes — formes LUES du socle
//!   (backup.py:138-151) et FIGÉES ici ;
//! - restore upsert ON CONFLICT / clear_existing / réponse compat ;
//! - sync-to-hub multipart (champs form exacts) + sync-from-hub ;
//! - list + delete.
//!
//! Tables de test créées par migration temporaire dans la base jetable
//! (parent items / enfant comments — ordre FK testé). Sans DATABASE_URL,
//! les tests DB se sautent silencieusement (convention rust/README.md).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::http::request::Request;
use axum::http::{header::AUTHORIZATION, header::CONTENT_TYPE, StatusCode};
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use base64::Engine;
use rsa::pkcs1::EncodeRsaPrivateKey;
use rsa::pkcs8::LineEnding;
use rsa::traits::PublicKeyParts;
use rsa::{RsaPrivateKey, RsaPublicKey};
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use tower::ServiceExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use hub_client::app::create_router;
use hub_client::backup;
use hub_client::config::Config;
use hub_client::database::apply_migrations;
use hub_client::state::AppState;

// ---------------------------------------------------------------------------
// Harness — config, clés RSA/JWKS/tokens (même pattern que test_core_routes.rs)
// ---------------------------------------------------------------------------

fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn test_config(
    server: &MockServer,
    uploads_dir: &str,
    registry_dir: &str,
) -> BTreeMap<String, String> {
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
        ("UPLOADS_DIR", uploads_dir),
        ("HUB_CLIENT_STORAGE_DIR", registry_dir),
    ])
}

/// State de test avec base injectée + JWKS servis par le serveur simulé ;
/// storage uploads + registry + cache JWKS redirigés (tmpdir — convention G3).
async fn state_with_dirs(
    server: &MockServer,
    pool: PgPool,
    key: &RsaPrivateKey,
    uploads: &PathBuf,
    registry: &PathBuf,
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
    let cfg = Arc::new(Config::from_map(&test_config(
        server,
        uploads.to_str().expect("uploads utf8"),
        registry.to_str().expect("registry utf8"),
    )));
    let jwks_cache = tempfile::tempdir().expect("tmpdir jwks").keep();
    let state = AppState::with_pool_and_jwks_cache(cfg, pool, jwks_cache.join("jwks.json"));
    state.auth.initialize().await.ok();
    state
}

/// State avec tmpdirs auto-gérés (la plupart des tests).
async fn state_with_db(server: &MockServer, pool: PgPool, key: &RsaPrivateKey) -> Arc<AppState> {
    let uploads = tempfile::tempdir().expect("tmpdir uploads").keep();
    let registry = tempfile::tempdir().expect("tmpdir registry").keep();
    state_with_dirs(server, pool, key, &uploads, &registry).await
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

async fn serve(router: axum::Router, req: Request<Body>) -> axum::response::Response {
    router.oneshot(req).await.expect("réponse in-process")
}

async fn json_body(response: axum::response::Response) -> (StatusCode, Value) {
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 16_777_216)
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

fn request_method(
    method: &str,
    uri: &str,
    token: Option<&str>,
    content_type: Option<&str>,
    body: Option<Vec<u8>>,
) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(token) = token {
        builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
    }
    if let Some(ct) = content_type {
        builder = builder.header(CONTENT_TYPE, ct);
    }
    builder
        .body(Body::from(body.unwrap_or_default()))
        .expect("requête")
}

/// Requête POST multipart (champs form + fichier) — le format attendu par
/// POST /api/admin/restore est construit à la main (aucune dépendance en plus).
fn multipart_req(
    uri: &str,
    token: &str,
    boundary: &str,
    fields: &[(&str, &str)],
    file_field: &str,
    file_name: &str,
    file_bytes: &[u8],
) -> Request<Body> {
    let mut body: Vec<u8> = Vec::new();
    for (name, value) in fields {
        body.extend_from_slice(
            format!(
                "--{b}\r\nContent-Disposition: form-data; name=\"{n}\"\r\n\r\n{v}\r\n",
                b = boundary,
                n = name,
                v = value
            )
            .as_bytes(),
        );
    }
    body.extend_from_slice(
        format!(
            "--{b}\r\nContent-Disposition: form-data; name=\"{f}\"; filename=\"{fn_}\"\r\nContent-Type: application/zip\r\n\r\n",
            b = boundary,
            f = file_field,
            fn_ = file_name
        )
        .as_bytes(),
    );
    body.extend_from_slice(file_bytes);
    body.extend_from_slice(format!("\r\n--{b}--\r\n", b = boundary).as_bytes());

    request_method(
        "POST",
        uri,
        Some(token),
        Some(&format!("multipart/form-data; boundary={boundary}")),
        Some(body),
    )
}

fn post_json_req(uri: &str, token: &str, body: Value) -> Request<Body> {
    request_method(
        "POST",
        uri,
        Some(token),
        Some("application/json"),
        Some(body.to_string().into_bytes()),
    )
}

// ---------------------------------------------------------------------------
// Harness DB — base jetable + migration temporaire (tables de test)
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
            eprintln!("⏭️ SKIP test backup : DATABASE_URL injoignable ({err})");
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
        eprintln!("⏭️ SKIP test backup : CREATE DATABASE impossible ({err})");
        return None;
    }
    let pool = match PgPool::connect(&swap_dbname(&base, &name)).await {
        Ok(pool) => pool,
        Err(err) => {
            eprintln!("⏭️ SKIP test backup : connexion base test impossible ({err})");
            return None;
        }
    };
    Some(TestDb { admin, pool, name })
}

const TEST_TABLES_SQL: &str = r#"
CREATE TABLE items (
    id SERIAL PRIMARY KEY,
    name TEXT NOT NULL,
    price NUMERIC(10,2),
    created_at TIMESTAMP,
    day DATE,
    data JSONB,
    payload BYTEA,
    active BOOLEAN,
    score DOUBLE PRECISION
);
CREATE TABLE user_preferences (
    id SERIAL PRIMARY KEY,
    user_id TEXT NOT NULL,
    theme TEXT
);
CREATE TABLE comments (
    id SERIAL PRIMARY KEY,
    item_id INTEGER NOT NULL REFERENCES items(id),
    body TEXT
);
"#;

/// Tables du fix round 1 (migration séparée — n'affecte que les nouveaux
/// tests, les anciens assertions de comptage restent inchangées).
const FIX1_TABLES_SQL: &str = r#"
CREATE TABLE numeric_edges (
    id SERIAL PRIMARY KEY,
    big_num NUMERIC,
    weird_num NUMERIC
);
CREATE TABLE ts_events (
    id SERIAL PRIMARY KEY,
    happened_at TIMESTAMP,
    seen_at TIMESTAMPTZ
);
"#;

impl TestDb {
    /// Applique la migration temporaire (tables parent/enfant FK) dans la
    /// base jetable — ordre FK testé par les restores.
    async fn with_tables(mut self) -> (Self, PgPool) {
        let dir = tempfile::tempdir().expect("tmpdir migrations");
        std::fs::write(dir.path().join("001_test_tables.sql"), TEST_TABLES_SQL)
            .expect("écriture migration");
        apply_migrations(&self.pool, vec![dir.path().to_path_buf()])
            .await
            .expect("migration tables de test");
        let pool = self.pool.clone();
        (self, pool)
    }

    /// Migration fix round 1 (tables numeric_edges / ts_events), appliquée
    /// EN PLUS de 001 — uniquement pour les tests I1/I2.
    async fn with_tables_fix1(mut self) -> (Self, PgPool) {
        let (this, pool) = self.with_tables().await;
        let dir = tempfile::tempdir().expect("tmpdir migrations fix1");
        std::fs::write(dir.path().join("002_fix1_tables.sql"), FIX1_TABLES_SQL)
            .expect("écriture migration fix1");
        apply_migrations(&pool, vec![dir.path().to_path_buf()])
            .await
            .expect("migration tables fix1");
        (this, pool)
    }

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
// Helpers métier tests — seed + backup + download
// ---------------------------------------------------------------------------

async fn seed_basic(pool: &PgPool) {
    for (name, score) in [("alpha", 1.5), ("beta", 2.5), ("gamma", 3.5)] {
        sqlx::query("INSERT INTO items (name, score) VALUES ($1, $2)")
            .bind(name)
            .bind(score)
            .execute(pool)
            .await
            .expect("seed item");
    }
    sqlx::query("INSERT INTO user_preferences (user_id, theme) VALUES ('u1', 'dark')")
        .execute(pool)
        .await
        .expect("seed pref");
    sqlx::query("INSERT INTO comments (item_id, body) VALUES (1, 'premier')")
        .execute(pool)
        .await
        .expect("seed comment");
}

/// Crée un backup via POST /api/admin/backup et retourne la réponse JSON.
async fn create_backup(router: axum::Router, admin_token: &str) -> (StatusCode, Value) {
    let response = serve(
        router,
        request_method("POST", "/api/admin/backup", Some(admin_token), None, None),
    )
    .await;
    json_body(response).await
}

/// Télécharge le ZIP d'un backup et retourne les bytes.
async fn download_zip(router: axum::Router, admin_token: &str, backup_id: &str) -> Vec<u8> {
    let uri = format!("/api/admin/backup/download?backup_id={backup_id}");
    let response = serve(router, get_req(&uri, Some(admin_token))).await;
    assert_eq!(response.status(), StatusCode::OK, "download 200");
    let bytes = axum::body::to_bytes(response.into_body(), 16_777_216)
        .await
        .expect("zip lisible");
    bytes.to_vec()
}

fn admin(key: &RsaPrivateKey) -> String {
    token(key, "admin", "user")
}

// ---------------------------------------------------------------------------
// Tests — estimate (math + human)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_estimate_math_and_human() {
    let Some(db) = setup_test_db().await else {
        return;
    };
    let (db, pool) = db.with_tables().await;
    let server = MockServer::start().await;
    let key = generate_key();
    let state = state_with_db(&server, pool.clone(), &key).await;
    seed_basic(&pool).await;

    let router = create_router(state.clone(), axum::Router::new());
    let (status, body) = json_body(
        serve(
            router,
            get_req("/api/admin/backup/estimate", Some(&admin(&key))),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "estimate 200 : {body}");

    // Math exacte (parité backup.py:445-485) : 400 B/ligne, ×1.1, 10 MB/s.
    let total_rows = 5.0; // 3 items + 1 pref + 1 comment
    let db_size = total_rows * 400.0;
    assert_eq!(body["tables"]["items"], 3);
    assert_eq!(body["total_tables"], 3);
    assert_eq!(body["total_rows"], 5);
    assert_eq!(body["database_size_bytes"], db_size as u64);
    assert_eq!(body["files_size_bytes"], 0, "pas de table uploaded_files");
    let total_size = (db_size * 1.1) as u64;
    assert_eq!(body["total_size_bytes"], total_size);
    let duration = total_size as f64 / backup::BYTES_PER_SECOND_ESTIMATE as f64;
    let got_duration = body["estimated_duration_seconds"]
        .as_f64()
        .expect("durée f64");
    assert!(
        (got_duration - duration).abs() < 1e-9,
        "{got_duration} vs {duration}"
    );
    // Formats human (parité utils.human_readable_size/duration).
    assert_eq!(body["total_size_human"], backup::human_bytes(total_size));
    assert_eq!(body["total_size_human"], "2.1 KB", "2200 bytes → 2.1 KB");
    assert_eq!(
        body["estimated_duration_human"],
        backup::human_duration(duration)
    );
    assert_eq!(body["estimated_duration_human"], "0 sec");
    assert_eq!(
        body["extra_files"],
        json!([]),
        "pas d'extras déclarés (v1 Rust)"
    );
    assert_eq!(body["files_by_category"], json!({}));
    assert_eq!(body["files_by_mime_type"], json!({}));
    assert_eq!(
        body["warning"],
        Value::Null,
        "backup minuscule → pas de warning"
    );

    db.teardown().await;
}

#[tokio::test]
async fn test_estimate_requires_auth() {
    let server = MockServer::start().await;
    let key = generate_key();
    // Pool paresseux (aucune DB requise pour les chemins 401/403).
    let uploads = tempfile::tempdir().expect("tmpdir uploads").keep();
    let registry = tempfile::tempdir().expect("tmpdir registry").keep();
    let cfg = Arc::new(Config::from_map(&test_config(
        &server,
        uploads.to_str().unwrap(),
        registry.to_str().unwrap(),
    )));
    let pool = hub_client::database::connect_lazy(&cfg);
    let state = state_with_db(&server, pool, &key).await;
    let router = create_router(state, axum::Router::new());
    // Sans token → 401 parité auth.py:779 ; viewer → 403 (gate ADMIN).
    let (status, body) =
        json_body(serve(router.clone(), get_req("/api/admin/backup/estimate", None)).await).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["detail"], "Token d'authentification requis");
    let (status, body) = json_body(
        serve(
            router,
            get_req(
                "/api/admin/backup/estimate",
                Some(&token(&key, "viewer", "user")),
            ),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "viewer < admin");
    assert_eq!(
        body["detail"],
        "Rôle insuffisant. Requis: admin, Actuel: viewer"
    );
}

// ---------------------------------------------------------------------------
// Tests — création backup : ZIP structure + checksum
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_backup_zip_structure() {
    let Some(db) = setup_test_db().await else {
        return;
    };
    let (db, pool) = db.with_tables().await;
    let server = MockServer::start().await;
    let key = generate_key();
    let uploads = tempfile::tempdir().expect("tmpdir uploads").keep();
    let registry = tempfile::tempdir().expect("tmpdir registry").keep();
    let state = state_with_dirs(&server, pool.clone(), &key, &uploads, &registry).await;
    seed_basic(&pool).await;

    let router = create_router(state.clone(), axum::Router::new());
    let admin_token = admin(&key);
    let (status, body) = create_backup(router.clone(), &admin_token).await;
    assert_eq!(status, StatusCode::OK, "backup 200 : {body}");
    assert_eq!(body["success"], true);
    assert_eq!(body["message"], "Backup créé avec succès");

    // Métadonnées réponse (parité backup.py:805-826).
    let metadata = &body["metadata"];
    assert_eq!(metadata["format_version"], "3.0");
    assert_eq!(metadata["app_slug"], "mon-app");
    assert_eq!(metadata["created_by"], "alice");
    assert_eq!(metadata["total_tables"], 3);
    assert_eq!(metadata["total_rows"], 5);
    assert_eq!(metadata["extra_files_count"], 0);
    assert_eq!(
        metadata["includes_files"], false,
        "parité : includes_files = files_added > 0 (aucun fichier uploadé ici)"
    );
    assert_eq!(metadata["table_stats"]["items"], 3);
    assert_eq!(metadata["table_stats"]["comments"], 1);
    let backup_id = metadata["backup_id"]
        .as_str()
        .expect("backup_id")
        .to_string();
    assert_eq!(backup_id.split('-').count(), 5, "backup_id = uuid4");
    let checksum = metadata["checksum"].as_str().expect("checksum").to_string();
    assert_eq!(checksum.len(), 64, "SHA-256 hex");
    assert_eq!(
        body["download_url"],
        json!(format!("/api/admin/backup/download?backup_id={backup_id}"))
    );

    // Le ZIP existe en storage (UPLOADS_DIR/_system/backups, parité
    // storage_manager owner=_system category=backups) et son SHA-256 est
    // exactement le checksum de la réponse.
    let zip_path = uploads
        .join("_system")
        .join("backups")
        .join(format!("backup_{backup_id}.zip"));
    assert!(zip_path.is_file(), "ZIP stocké : {}", zip_path.display());
    let zip_bytes = std::fs::read(&zip_path).expect("lecture ZIP");
    assert_eq!(
        backup::compute_checksum(&zip_bytes),
        checksum,
        "checksum = SHA-256 du ZIP"
    );

    // Structure data.json : metadata (ordre figé) + data (tables/lignes).
    let data_json = backup::zip_data_json(&zip_bytes).expect("data.json lisible");
    let md = &data_json["metadata"];
    let keys: Vec<&String> = md.as_object().expect("metadata objet").keys().collect();
    assert_eq!(
        keys,
        vec![
            "backup_id",
            "app_slug",
            "app_version",
            "created_at",
            "created_by",
            "format_version",
            "tables",
            "extra_files",
            "table_stats",
        ],
        "ordre JSON préservé (serde_json preserve_order) — parité backup.py:703-719"
    );
    assert_eq!(md["backup_id"], backup_id);
    assert_eq!(md["format_version"], "3.0");
    assert_eq!(md["created_by"], "alice");
    assert_eq!(
        md["tables"],
        json!(["comments", "items", "user_preferences"]),
        "tables découvertes (ordre alphabétique — parité inspector.get_table_names)"
    );
    assert_eq!(md["extra_files"], json!([]));
    assert_eq!(md["table_stats"]["items"], 3);
    let data = &data_json["data"];
    assert_eq!(data["items"].as_array().expect("rows").len(), 3);
    assert_eq!(data["user_preferences"].as_array().expect("rows").len(), 1);
    assert_eq!(data["comments"].as_array().expect("rows").len(), 1);
    assert_eq!(data["items"][0]["name"], "alpha");
    assert_eq!(data["items"][0]["id"], 1);

    // Le ZIP téléchargé = le ZIP stocké (bytes identiques).
    let downloaded = download_zip(router, &admin_token, &backup_id).await;
    assert_eq!(downloaded, zip_bytes, "download = fichier stocké");

    db.teardown().await;
}

// ---------------------------------------------------------------------------
// Tests — markers __type__ (formes LUES du socle backup.py:138-151, FIGÉES)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_typed_markers_roundtrip() {
    let Some(db) = setup_test_db().await else {
        return;
    };
    let (db, pool) = db.with_tables().await;
    let server = MockServer::start().await;
    let key = generate_key();
    let state = state_with_db(&server, pool.clone(), &key).await;

    sqlx::query(
        "INSERT INTO items (name, price, created_at, day, data, payload, active, score) \
         VALUES ($1, $2, $3, $4, $5::jsonb, $6, $7, $8)",
    )
    .bind("typé")
    .bind(rust_decimal::Decimal::from_str_exact("3.14").unwrap())
    .bind(
        chrono::NaiveDate::from_ymd_opt(2024, 1, 15)
            .unwrap()
            .and_hms_opt(10, 30, 0)
            .unwrap(),
    )
    .bind(chrono::NaiveDate::from_ymd_opt(2024, 2, 29).unwrap())
    .bind(r#"{"a": 1}"#)
    .bind(vec![0x00u8, 0xff])
    .bind(true)
    .bind(2.5f64)
    .execute(&pool)
    .await
    .expect("seed typé");

    let router = create_router(state.clone(), axum::Router::new());
    let admin_token = admin(&key);
    let (_, body) = create_backup(router.clone(), &admin_token).await;
    let backup_id = body["metadata"]["backup_id"].as_str().unwrap().to_string();
    let zip_bytes = download_zip(router.clone(), &admin_token, &backup_id).await;

    // Formes EXACTES lues dans routes/backup.py:138-151 (_serialize_value) :
    // datetime → {"__type__": "datetime", "value": <isoformat>}
    // date     → {"__type__": "date", "value": <isoformat>}
    // Decimal  → {"__type__": "decimal", "value": <str(decimal)>}
    // bytes    → {"__type__": "bytes", "value": <base64 std>}
    let data_json = backup::zip_data_json(&zip_bytes).expect("data.json");
    let row = &data_json["data"]["items"][0];
    assert_eq!(
        row["price"],
        json!({"__type__": "decimal", "value": "3.14"}),
        "NUMERIC → marker decimal (str(Decimal))"
    );
    assert_eq!(
        row["created_at"],
        json!({"__type__": "datetime", "value": "2024-01-15T10:30:00"}),
        "TIMESTAMP sans tz → marker datetime isoformat naïf"
    );
    assert_eq!(
        row["day"],
        json!({"__type__": "date", "value": "2024-02-29"}),
        "DATE → marker date"
    );
    assert_eq!(
        row["payload"],
        json!({"__type__": "bytes", "value": "AP8="}),
        "BYTEA → marker bytes base64 (0x00 0xFF)"
    );
    assert_eq!(row["active"], true);
    assert_eq!(row["score"], 2.5);
    assert_eq!(row["name"], "typé");

    // Roundtrip : restore du même ZIP (clear_existing) → valeurs DB identiques.
    let (status, restore_body) = json_body(
        serve(
            router,
            multipart_req(
                "/api/admin/restore",
                &admin_token,
                "restoreboundary",
                &[("clear_existing", "true")],
                "file",
                "backup.zip",
                &zip_bytes,
            ),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "restore 200 : {restore_body}");
    assert_eq!(restore_body["success"], true);

    let row = sqlx::query(
        "SELECT price, created_at, day, payload, active, score, data FROM items WHERE name = 'typé'",
    )
    .fetch_one(&pool)
    .await
    .expect("row restaurée");
    let price: rust_decimal::Decimal = row.try_get(0).expect("price");
    assert_eq!(price.to_string(), "3.14");
    let created_at: chrono::NaiveDateTime = row.try_get(1).expect("created_at");
    assert_eq!(created_at.to_string(), "2024-01-15 10:30:00");
    let day: chrono::NaiveDate = row.try_get(2).expect("day");
    assert_eq!(day.to_string(), "2024-02-29");
    let payload: Vec<u8> = row.try_get(3).expect("payload");
    assert_eq!(payload, vec![0x00u8, 0xff]);
    let active: bool = row.try_get(4).expect("active");
    assert!(active);
    let score: f64 = row.try_get(5).expect("score");
    assert_eq!(score, 2.5);
    // JSONB : lecture typée (le decode String brut inclurait l'octet de
    // version du format binaire jsonb).
    let data: serde_json::Value = row.try_get_unchecked(6).expect("data");
    assert_eq!(data, json!({"a": 1}), "JSONB roundtrip");

    db.teardown().await;
}

// ---------------------------------------------------------------------------
// Tests — restore upsert / clear_existing / réponse compat
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_restore_upsert_existing_pk() {
    let Some(db) = setup_test_db().await else {
        return;
    };
    let (db, pool) = db.with_tables().await;
    let server = MockServer::start().await;
    let key = generate_key();
    let state = state_with_db(&server, pool.clone(), &key).await;
    seed_basic(&pool).await;

    let router = create_router(state.clone(), axum::Router::new());
    let admin_token = admin(&key);
    let (_, body) = create_backup(router.clone(), &admin_token).await;
    let backup_id = body["metadata"]["backup_id"].as_str().unwrap().to_string();
    let zip_bytes = download_zip(router.clone(), &admin_token, &backup_id).await;

    // Modification hors backup : le restore upsert doit rétablir la valeur.
    sqlx::query("UPDATE items SET name = 'modifié' WHERE id = 1")
        .execute(&pool)
        .await
        .expect("update");
    let name: String = sqlx::query_scalar("SELECT name FROM items WHERE id = 1")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(name, "modifié", "précondition : ligne changée");

    let (status, restore_body) = json_body(
        serve(
            router,
            multipart_req(
                "/api/admin/restore",
                &admin_token,
                "upsertboundary",
                &[("clear_existing", "false")],
                "file",
                "backup.zip",
                &zip_bytes,
            ),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "restore 200 : {restore_body}");
    assert_eq!(
        restore_body["success"], true,
        "pas d'erreur PK : upsert ON CONFLICT"
    );
    // Parité Python : imported++ par ligne exécutée (upsert inclus).
    assert_eq!(restore_body["tables_restored"]["items"]["imported"], 3);
    let name: String = sqlx::query_scalar("SELECT name FROM items WHERE id = 1")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(name, "alpha", "valeur du backup restaurée par l'upsert");
    // Pas de duplication de lignes.
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM items")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 3);

    db.teardown().await;
}

#[tokio::test]
async fn test_restore_clear_existing_deletes_first() {
    let Some(db) = setup_test_db().await else {
        return;
    };
    let (db, pool) = db.with_tables().await;
    let server = MockServer::start().await;
    let key = generate_key();
    let state = state_with_db(&server, pool.clone(), &key).await;
    seed_basic(&pool).await;

    let router = create_router(state.clone(), axum::Router::new());
    let admin_token = admin(&key);
    let (_, body) = create_backup(router.clone(), &admin_token).await;
    let backup_id = body["metadata"]["backup_id"].as_str().unwrap().to_string();
    let zip_bytes = download_zip(router.clone(), &admin_token, &backup_id).await;

    // Ligne ajoutée APRÈS le backup : clear_existing=true doit la supprimer.
    sqlx::query("INSERT INTO items (name, score) VALUES ('hors-backup', 9.9)")
        .execute(&pool)
        .await
        .expect("extra row");
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM items")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 4, "précondition : 4 items");

    let (status, restore_body) = json_body(
        serve(
            router,
            multipart_req(
                "/api/admin/restore",
                &admin_token,
                "clearboundary",
                &[("clear_existing", "true")],
                "file",
                "backup.zip",
                &zip_bytes,
            ),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "restore 200 : {restore_body}");
    assert_eq!(restore_body["success"], true);
    assert_eq!(restore_body["tables_restored"]["items"]["imported"], 3);
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM items")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 3, "clear_existing a supprimé la ligne hors-backup");
    let hors: Option<i64> =
        sqlx::query_scalar("SELECT COUNT(*) FROM items WHERE name = 'hors-backup'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(hors, Some(0));
    // clear_existing=true → DELETE (ordre topologique inverse) puis INSERT
    // simple : comments (enfant) restauré sans erreur FK (ordre Kahn + savepoints).
    assert_eq!(restore_body["tables_restored"]["comments"]["imported"], 1);
    assert_eq!(
        restore_body["errors"],
        json!([]),
        "aucune erreur FK (ordre Kahn)"
    );

    db.teardown().await;
}

#[tokio::test]
async fn test_restore_response_schema_compat_fields() {
    let Some(db) = setup_test_db().await else {
        return;
    };
    let (db, pool) = db.with_tables().await;
    let server = MockServer::start().await;
    let key = generate_key();
    let state = state_with_db(&server, pool.clone(), &key).await;
    seed_basic(&pool).await;

    let router = create_router(state.clone(), axum::Router::new());
    let admin_token = admin(&key);
    let (_, body) = create_backup(router.clone(), &admin_token).await;
    let backup_id = body["metadata"]["backup_id"].as_str().unwrap().to_string();
    let zip_bytes = download_zip(router.clone(), &admin_token, &backup_id).await;

    let (status, restore_body) = json_body(
        serve(
            router,
            multipart_req(
                "/api/admin/restore",
                &admin_token,
                "schemaboundary",
                &[("clear_existing", "false")],
                "file",
                "backup.zip",
                &zip_bytes,
            ),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // Schéma EXACT l.1147-1165 — les 16 champs, dans l'ordre.
    let keys: Vec<&String> = restore_body.as_object().expect("objet").keys().collect();
    assert_eq!(
        keys,
        vec![
            "success",
            "message",
            "format_version",
            "tables_restored",
            "total_tables",
            "total_imported",
            "total_updated",
            "total_skipped",
            "files_restored",
            "extra_files_restored",
            "errors",
            "warnings",
            "items_restored",
            "preferences_restored",
            "items_skipped",
            "files_skipped",
        ],
        "schéma restore figé (champs compat inclus)"
    );
    assert_eq!(restore_body["success"], true);
    assert_eq!(restore_body["message"], "Restauration terminée avec succès");
    assert_eq!(restore_body["format_version"], "3.0");
    assert_eq!(restore_body["total_tables"], 3);
    assert_eq!(restore_body["total_imported"], 5);
    assert_eq!(restore_body["total_updated"], 0);
    assert_eq!(restore_body["total_skipped"], 0);
    assert_eq!(restore_body["files_restored"], 0);
    assert_eq!(restore_body["extra_files_restored"], 0);
    assert_eq!(restore_body["errors"], json!([]));
    assert_eq!(restore_body["warnings"], json!([]));
    // Champs compat ancien format : tables items/user_preferences du backup
    // de test → imported (3 et 1), skipped 0 ; files_skipped toujours 0.
    assert_eq!(restore_body["items_restored"], 3);
    assert_eq!(restore_body["preferences_restored"], 1);
    assert_eq!(restore_body["items_skipped"], 0);
    assert_eq!(restore_body["files_skipped"], 0);

    db.teardown().await;
}

// ---------------------------------------------------------------------------
// Tests — sync-to-hub (multipart) + sync-from-hub
// ---------------------------------------------------------------------------

/// State « enregistré » pour les tests sync : tmpdirs explicites +
/// credentials registry préchargées (M2M mint sans register) + is_registered.
async fn sync_state(
    server: &MockServer,
    pool: PgPool,
    key: &RsaPrivateKey,
) -> (Arc<AppState>, PathBuf) {
    let uploads = tempfile::tempdir().expect("tmpdir uploads").keep();
    let registry = tempfile::tempdir().expect("tmpdir registry").keep();
    std::fs::write(
        registry.join(".hub_credentials"),
        format!("cid-1\nsec-1\n{}", hub_client::config::app_version()),
    )
    .expect("credentials préchargées");
    let state = state_with_dirs(server, pool, key, &uploads, &registry).await;
    state
        .is_registered
        .store(true, std::sync::atomic::Ordering::Relaxed);
    (state, registry)
}

#[tokio::test]
async fn test_sync_to_hub_multipart_fields() {
    let Some(db) = setup_test_db().await else {
        return;
    };
    let (db, pool) = db.with_tables().await;
    let server = MockServer::start().await;
    let key = generate_key();
    let (state, _registry_dir) = sync_state(&server, pool.clone(), &key).await;
    seed_basic(&pool).await;

    // Mint M2M (demandé par call_hub_endpoint_multipart) + endpoint Hub.
    let now = chrono::Utc::now();
    Mock::given(method("POST"))
        .and(path("/api/auth/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "tok-m2m",
            "expires_at": now.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/apps/mon-app/backup"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"success": true})))
        .mount(&server)
        .await;

    let router = create_router(state.clone(), axum::Router::new());
    let admin_token = admin(&key);
    let (status, body) = json_body(
        serve(
            router,
            post_json_req(
                "/api/admin/sync-to-hub",
                &admin_token,
                json!({"description": "sync test"}),
            ),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "sync-to-hub 200 : {body}");
    assert_eq!(body["success"], true);
    assert_eq!(body["message"], "Backup synchronisé avec le Hub");
    let backup_id = body["backup_id"].as_str().expect("backup_id").to_string();
    assert_eq!(body["metadata"]["format_version"], "3.0");

    // Champs multipart EXACTS envoyés au Hub (parité backup.py:1240-1254).
    let requests = server
        .received_requests()
        .await
        .expect("requêtes enregistrées");
    let backup_req = requests
        .iter()
        .find(|r| r.url.path() == "/api/apps/mon-app/backup")
        .expect("appel backup Hub");
    assert_eq!(backup_req.method.as_str(), "POST");
    let auth = backup_req
        .headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .expect("Authorization M2M");
    assert_eq!(auth, "Bearer tok-m2m");
    let content_type = backup_req
        .headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .expect("content-type multipart")
        .to_string();
    assert!(
        content_type.starts_with("multipart/form-data"),
        "{content_type}"
    );
    let body_text = String::from_utf8_lossy(&backup_req.body).to_string();
    for field in [
        "backup_id",
        "app_version",
        "format_version",
        "total_tables",
        "total_rows",
        "total_files",
        "checksum",
        "description",
    ] {
        assert!(
            body_text.contains(&format!("name=\"{field}\"")),
            "champ form '{field}' présent dans le multipart"
        );
    }
    assert!(
        body_text.contains("name=\"file\"; filename="),
        "partie fichier 'file' présente"
    );
    assert!(body_text.contains(&backup_id), "backup_id transmis");
    assert!(body_text.contains("sync test"), "description transmise");
    assert!(backup_req.body.len() > 200, "le ZIP est embarqué");

    db.teardown().await;
}

#[tokio::test]
async fn test_sync_from_hub_end_to_end() {
    let Some(db) = setup_test_db().await else {
        return;
    };
    let (db, pool) = db.with_tables().await;
    let server = MockServer::start().await;
    let key = generate_key();
    let (state, _registry_dir) = sync_state(&server, pool.clone(), &key).await;

    let now = chrono::Utc::now();
    Mock::given(method("POST"))
        .and(path("/api/auth/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "tok-m2m",
            "expires_at": now.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/apps/mon-app/backup/latest"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"backup_id": "b-latest-1"})))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/apps/mon-app/backup/b-latest-1/restore"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "success": true,
            "message": "Restauration terminée avec succès",
            "format_version": "3.0",
            "tables_restored": {"items": {"imported": 3, "updated": 0, "skipped": 0}},
            "total_tables": 1,
            "total_imported": 3,
            "total_updated": 0,
            "total_skipped": 0,
            "files_restored": 0,
            "errors": [],
            "warnings": []
        })))
        .mount(&server)
        .await;

    let router = create_router(state.clone(), axum::Router::new());
    let admin_token = admin(&key);
    let (status, body) = json_body(
        serve(
            router,
            post_json_req(
                "/api/admin/sync-from-hub",
                &admin_token,
                json!({"clear_existing": true}),
            ),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "sync-from-hub 200 : {body}");
    // Mapping de réponse (parité backup.py:1356-1375) + champs compat.
    assert_eq!(body["success"], true);
    assert_eq!(body["message"], "Restauration terminée avec succès");
    assert_eq!(body["format_version"], "3.0");
    assert_eq!(body["total_tables"], 1);
    assert_eq!(body["total_imported"], 3);
    assert_eq!(body["items_restored"], 0);
    assert_eq!(body["preferences_restored"], 0);
    assert_eq!(body["items_skipped"], 0);
    assert_eq!(body["files_skipped"], 0);
    // Le clear_existing a bien été transmis au Hub.
    let requests = server
        .received_requests()
        .await
        .expect("requêtes enregistrées");
    let restore_req = requests
        .iter()
        .find(|r| r.url.path() == "/api/apps/mon-app/backup/b-latest-1/restore")
        .expect("appel restore Hub");
    let req_body = serde_json::from_slice::<Value>(&restore_req.body).expect("json Hub");
    assert_eq!(req_body, json!({"clear_existing": true}));

    db.teardown().await;
}

// ---------------------------------------------------------------------------
// Tests — list + delete
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_list_and_delete() {
    let Some(db) = setup_test_db().await else {
        return;
    };
    let (db, pool) = db.with_tables().await;
    let server = MockServer::start().await;
    let key = generate_key();
    let state = state_with_db(&server, pool.clone(), &key).await;
    seed_basic(&pool).await;

    let router = create_router(state.clone(), axum::Router::new());
    let admin_token = admin(&key);

    // Liste vide au départ.
    let (status, body) = json_body(
        serve(
            router.clone(),
            get_req("/api/admin/backup/list", Some(&admin_token)),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!([]));

    // Deux backups → liste triée created_at desc, métadonnées du data.json.
    let (_, b1) = create_backup(router.clone(), &admin_token).await;
    let (_, b2) = create_backup(router.clone(), &admin_token).await;
    let id1 = b1["metadata"]["backup_id"].as_str().unwrap().to_string();
    let id2 = b2["metadata"]["backup_id"].as_str().unwrap().to_string();
    let (status, list) = json_body(
        serve(
            router.clone(),
            get_req("/api/admin/backup/list", Some(&admin_token)),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let entries = list.as_array().expect("liste");
    assert_eq!(entries.len(), 2);
    assert_eq!(
        entries[0]["backup_id"], id2,
        "plus récent d'abord (created_at desc)"
    );
    assert_eq!(entries[1]["backup_id"], id1);
    for entry in entries {
        assert_eq!(entry["app_slug"], "mon-app");
        assert_eq!(entry["created_by"], "alice");
        // Compat ancien format : table_stats["items"] / ["user_preferences"].
        assert_eq!(entry["total_items"], 3, "table_stats['items']");
        assert_eq!(
            entry["total_preferences"], 1,
            "table_stats['user_preferences']"
        );
        assert_eq!(entry["total_test_data"], 0);
        assert_eq!(entry["total_files"], 0, "aucun fichier uploadé");
        assert_eq!(entry["includes_files"], false);
        assert_eq!(entry["checksum"].as_str().map(str::len), Some(64));
        assert!(entry["total_size_bytes"].as_i64().expect("size") > 0);
        assert!(entry["total_size_human"].is_string());
        assert!(entry["app_version"].is_string());
        assert!(entry["created_at"].is_string());
    }

    // DELETE → 200 shape MessageResponse ; re-DELETE → 404 detail exact.
    let (status, del) = json_body(
        serve(
            router.clone(),
            request_method(
                "DELETE",
                &format!("/api/admin/backup/{id1}"),
                Some(&admin_token),
                None,
                None,
            ),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        del,
        json!({"message": "Backup supprimé", "detail": format!("ID: {id1}")})
    );
    let (status, del2) = json_body(
        serve(
            router.clone(),
            request_method(
                "DELETE",
                &format!("/api/admin/backup/{id1}"),
                Some(&admin_token),
                None,
                None,
            ),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(del2["detail"], "Backup non trouvé");

    // Download d'un backup supprimé → 404.
    let response = serve(
        router,
        get_req(
            &format!("/api/admin/backup/download?backup_id={id1}"),
            Some(&admin_token),
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    db.teardown().await;
}

// ---------------------------------------------------------------------------
// Tests — fix round 1 : I1 (GUC TimeZone vs timestamp naïf) et I2 (NUMERIC
// indécodable : NaN / précision > 96-bit mantisse rust_decimal)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_numeric_nan_and_high_precision_roundtrip() {
    let Some(db) = setup_test_db().await else {
        return;
    };
    let (db, pool) = db.with_tables_fix1().await;
    let server = MockServer::start().await;
    let key = generate_key();
    let state = state_with_db(&server, pool.clone(), &key).await;

    // Valeurs hors périmètre rust_decimal : NaN (wire binaire spécial
    // 0xC000) et précision 44 chiffres (> 96-bit mantisse) + échelle 2.
    let weird = "12345678901234567890123456789012345678901234.78";
    sqlx::query(
        "INSERT INTO numeric_edges (big_num, weird_num) VALUES ('NaN'::numeric, $1::numeric)",
    )
    .bind(weird)
    .execute(&pool)
    .await
    .expect("seed numeric_edges");

    let router = create_router(state.clone(), axum::Router::new());
    let admin_token = admin(&key);
    let (_, body) = create_backup(router.clone(), &admin_token).await;
    let backup_id = body["metadata"]["backup_id"].as_str().unwrap().to_string();
    let zip_bytes = download_zip(router.clone(), &admin_token, &backup_id).await;

    // EXPORT fidèle (pas de Null silencieux) : marker decimal exactement
    // sous la forme Python {"__type__": "decimal", "value": str(Decimal)}.
    let data_json = backup::zip_data_json(&zip_bytes).expect("data.json");
    let row = &data_json["data"]["numeric_edges"][0];
    assert_eq!(
        row["big_num"],
        json!({"__type__": "decimal", "value": "NaN"}),
        "NaN exporté texte fidèle (Pas de Value::Null)"
    );
    assert_eq!(
        row["weird_num"],
        json!({"__type__": "decimal", "value": weird}),
        "précision 44 chiffres + échelle 2 exportée exactement"
    );

    // Scénario exact du finding : upsert du restore ÉCRASE la vraie valeur
    // par NULL si l'export avait perdu l'information. On corrompt les lignes
    // puis restore en upsert (clear_existing=false).
    sqlx::query("UPDATE numeric_edges SET big_num = NULL, weird_num = 0")
        .execute(&pool)
        .await
        .expect("corruption");
    let (status, restore_body) = json_body(
        serve(
            router,
            multipart_req(
                "/api/admin/restore",
                &admin_token,
                "numericboundary",
                &[("clear_existing", "false")],
                "file",
                "backup.zip",
                &zip_bytes,
            ),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "restore 200 : {restore_body}");
    assert_eq!(
        restore_body["tables_restored"]["numeric_edges"]["imported"], 1,
        "ligne NaN+précision importée sans erreur"
    );

    // RESTORE fidèle : les vraies valeurs sont rétablies (pas de Null, pas
    // d'altération de texte).
    let (big_text, weird_text): (String, String) =
        sqlx::query_as("SELECT big_num::text, weird_num::text FROM numeric_edges WHERE id = 1")
            .fetch_one(&pool)
            .await
            .expect("ligne après restore");
    assert_eq!(big_text, "NaN", "NaN restitué (pas de NULL)");
    assert_eq!(weird_text, weird, "précision restituée exactement");

    db.teardown().await;
}

#[tokio::test]
async fn test_restore_naive_timestamp_no_tz_shift() {
    let Some(db) = setup_test_db().await else {
        return;
    };
    let (db, pool) = db.with_tables_fix1().await;
    let server = MockServer::start().await;
    let key = generate_key();
    let uploads = tempfile::tempdir().expect("tmpdir uploads").keep();
    let registry = tempfile::tempdir().expect("tmpdir registry").keep();
    let state = state_with_dirs(&server, pool.clone(), &key, &uploads, &registry).await;

    sqlx::query("INSERT INTO ts_events (happened_at, seen_at) VALUES ($1, $2)")
        .bind(
            chrono::NaiveDate::from_ymd_opt(2024, 1, 15)
                .unwrap()
                .and_hms_opt(10, 30, 0)
                .unwrap(),
        )
        .bind(chrono::DateTime::parse_from_rfc3339("2024-01-15T10:30:00Z").unwrap())
        .execute(&pool)
        .await
        .expect("seed ts_events");

    let router = create_router(state.clone(), axum::Router::new());
    let admin_token = admin(&key);
    let (_, body) = create_backup(router.clone(), &admin_token).await;
    let backup_id = body["metadata"]["backup_id"].as_str().unwrap().to_string();
    let zip_bytes = download_zip(router.clone(), &admin_token, &backup_id).await;

    // Marker exporté : datetime naïf sans offset (forme socle).
    let data_json = backup::zip_data_json(&zip_bytes).expect("data.json");
    assert_eq!(
        data_json["data"]["ts_events"][0]["happened_at"],
        json!({"__type__": "datetime", "value": "2024-01-15T10:30:00"}),
    );

    // Corruption de la ligne (scénario upsert).
    sqlx::query("UPDATE ts_events SET happened_at = '1999-01-01 00:00:00'")
        .execute(&pool)
        .await
        .expect("corruption");

    // I1 : timezone de session non-UTC (Kiritimati = +14, pas de DST).
    // NB : sqlx force `TimeZone=UTC` dans le startup packet (establish.rs) et
    // l'option startup `options` ne prend pas dessus — le scénario du finding
    // est une session DONT LA TZ A ÉTÉ CHANGÉE après connexion (code
    // applicatif / middleware) : on la reproduit via after_connect.
    let base_url = std::env::var("DATABASE_URL")
        .or_else(|_| std::env::var("HUB_TEST_DATABASE_URL"))
        .expect("DATABASE_URL (garanti par setup_test_db)");
    let opts: sqlx::postgres::PgConnectOptions = swap_dbname(&base_url, &db.name)
        .parse()
        .expect("options pg");
    let pool2 = sqlx::pool::PoolOptions::<sqlx::Postgres>::new()
        .after_connect(|conn, _| {
            Box::pin(async move {
                sqlx::query("SET timezone TO 'Pacific/Kiritimati'")
                    .execute(&mut *conn)
                    .await?;
                Ok(())
            })
        })
        .connect_with(opts)
        .await
        .expect("pool2");
    {
        // Garde-fou du scénario : la session du restore est bien +14.
        let mut probe = pool2.acquire().await.expect("probe conn");
        let tz: String = sqlx::query_scalar("SHOW timezone")
            .fetch_one(&mut *probe)
            .await
            .expect("show tz");
        assert_eq!(
            tz, "Pacific/Kiritimati",
            "session restore décalée (+14) — précondition du scénario I1"
        );
    }
    let state2 = state_with_dirs(&server, pool2.clone(), &key, &uploads, &registry).await;
    let router2 = create_router(state2.clone(), axum::Router::new());
    let (status, restore_body) = json_body(
        serve(
            router2,
            multipart_req(
                "/api/admin/restore",
                &admin_token,
                "tzboundary",
                &[("clear_existing", "false")],
                "file",
                "backup.zip",
                &zip_bytes,
            ),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "restore 200 : {restore_body}");
    assert_eq!(restore_body["tables_restored"]["ts_events"]["imported"], 1);

    // Lecture sur connexion dédiée en UTC (le rendu ::text d'un timestamptz
    // dépend du TimeZone de session ; le naïf est TZ-indépendant).
    let mut reader = pool2.acquire().await.expect("connexion lecture");
    sqlx::query("SET TimeZone = 'UTC'")
        .execute(&mut *reader)
        .await
        .expect("SET tz");

    // fix I1 : le naïf est restitué EXACTEMENT (bind NaiveDateTime, aucun
    // cast via GUC) ; l'ancien code donnait '2024-01-16 00:30:00' (+14 h).
    let (happened_text, seen_text): (String, String) =
        sqlx::query_as("SELECT happened_at::text, seen_at::text FROM ts_events WHERE id = 1")
            .fetch_one(&mut *reader)
            .await
            .expect("ligne après restore");
    assert_eq!(
        happened_text, "2024-01-15 10:30:00",
        "timestamp naïf restauré sans décalage GUC (fix I1)"
    );
    assert_eq!(
        seen_text, "2024-01-15 10:30:00+00",
        "timestamptz restauré à l'instant identique"
    );

    db.teardown().await;
}
