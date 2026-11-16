// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

//! Tests de parité outbox ↔ socle Python (`hub_socle/outbox.py`) :
//! enqueue (défauts `headers or {}`, `target_slug or "unknown"`, méthode
//! uppercased), claim `FOR UPDATE SKIP LOCKED` (pending/failed dus +
//! in_progress stale 600 s), backoff `30·2^(retry_count-1)`, dead letter
//! après max_retries, stats, retention cleanup, mécanique worker.
//!
//! Livraison testée contre wiremock (200 → delivered, 500 → retry puis
//! dead letter). Aucun sleep : les états sont forcés par SQL direct
//! (`next_retry_at` passé, `delivered_at` vieilli…). Le PostgreSQL est le
//! même harness jetable que `test_database.rs` — skip gracieux sans
//! `DATABASE_URL`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use sqlx::PgPool;

use hub_client::database::apply_migrations;
use hub_client::m2m::{AuthProvider, GuaranteeSink, OUTBOX_DEFAULT_MAX_RETRIES};
use hub_client::outbox::{
    backoff_seconds, OutboxService, BASE_BACKOFF_SECONDS, DELIVERED_RETENTION_DAYS,
    FAILED_RETENTION_DAYS,
};

// ---------------------------------------------------------------------------
// Harness — base jetable par test (même pattern que test_database.rs)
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
            eprintln!("⏭️ SKIP test outbox : DATABASE_URL injoignable ({err})");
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
        eprintln!("⏭️ SKIP test outbox : CREATE DATABASE impossible ({err})");
        return None;
    }
    let pool = match PgPool::connect(&swap_dbname(&base, &name)).await {
        Ok(pool) => pool,
        Err(err) => {
            eprintln!("⏭️ SKIP test outbox : connexion base test impossible ({err})");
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

    /// Pool + migrations crate (table `outbox` socle 090/091) appliquées.
    async fn with_migrations() -> Option<(TestDb, PgPool)> {
        let db = setup_test_db().await?;
        let dirs = vec![std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations")];
        apply_migrations(&db.pool, dirs)
            .await
            .expect("migrations crate (table outbox)");
        let pool = db.pool.clone();
        Some((db, pool))
    }
}

/// Service outbox avec horloge injectée et provider stub (aucun Hub réel).
fn service(pool: PgPool, provider: std::sync::Arc<StubProvider>) -> OutboxService {
    OutboxService::new(pool, provider)
        .with_clock(std::sync::Arc::new(hub_client::registry::SystemClock))
}

/// URL de livraison qui échoue instantanément (connexion refusée, aucun
/// timeout réseau — port réservé, non routable localement).
const UNREACHABLE_URL: &str = "http://127.0.0.1:1/hook";

// ---------------------------------------------------------------------------
// AuthProvider stub — régénère un token figé (équivaut _outbox_auth_provider)
// ---------------------------------------------------------------------------

struct StubProvider {
    token: Option<String>,
    calls: AtomicUsize,
    slugs: Mutex<Vec<Option<String>>>,
}

impl StubProvider {
    fn with_token(token: &str) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            token: Some(token.to_string()),
            calls: AtomicUsize::new(0),
            slugs: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl AuthProvider for StubProvider {
    async fn headers(&self, target_slug: Option<&str>) -> Option<Value> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.slugs
            .lock()
            .unwrap()
            .push(target_slug.map(str::to_string));
        self.token.as_ref().map(|token| {
            json!({
                "Authorization": format!("Bearer {token}"),
                "X-Slug": target_slug.unwrap_or("unknown"),
            })
        })
    }
}

// ---------------------------------------------------------------------------
// Helpers SQL directs (états forcés — aucun sleep)
// ---------------------------------------------------------------------------

async fn row(pool: &PgPool, id: i64) -> (String, Option<DateTime<Utc>>, i32, Option<String>) {
    let (status, next_retry_at, retry_count, last_error): (
        String,
        Option<DateTime<Utc>>,
        i32,
        Option<String>,
    ) = sqlx::query_as(
        "SELECT status, next_retry_at, retry_count, last_error FROM outbox WHERE id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .expect("ligne outbox");
    (status, next_retry_at, retry_count, last_error)
}

async fn force_retry_due(pool: &PgPool, id: i64) {
    sqlx::query("UPDATE outbox SET next_retry_at = NOW() - INTERVAL '1 second' WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await
        .expect("update next_retry_at");
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_enqueue_and_claim_skip_locked() {
    let Some((db, pool)) = TestDb::with_migrations().await else {
        return;
    };
    let svc = std::sync::Arc::new(service(pool.clone(), StubProvider::with_token("tok")));

    // Enqueue via le trait GuaranteeSink (OutboxService EST le sink).
    let sink: std::sync::Arc<dyn GuaranteeSink> = svc.clone();
    let id = sink
        .enqueue(
            "http://127.0.0.1:1/hook".to_string(),
            "post".to_string(),
            None,
            Some(json!({"a": 1})),
            None,
            None,
            OUTBOX_DEFAULT_MAX_RETRIES,
        )
        .await;
    assert!(id > 0, "id généré par la séquence");

    // Défauts de parité : target_slug="unknown", method uppercased,
    // headers {} (None → {}, parité `headers or {}`), retry 0, max 10.
    let row: (String, String, Value, Value, Option<Value>, i32, i32) = sqlx::query_as(
        "SELECT target_slug, method, headers, COALESCE(payload, '{}'::jsonb), \
         auth_context, retry_count, max_retries FROM outbox WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .expect("ligne enqueued");
    assert_eq!(row.0, "unknown", "target_slug or \"unknown\"");
    assert_eq!(row.1, "POST", "method.upper()");
    assert_eq!(row.2, json!({}), "headers None → {{}} (ledger G2 M4)");
    assert_eq!(row.3, json!({"a": 1}));
    assert_eq!(row.4, None);
    assert_eq!(row.5, 0);
    assert_eq!(row.6, 10);
    // next_retry_at positionné à l'enqueue (due immédiatement), created_at/
    // scheduled_at par défauts DB.
    let (_, next_retry_at, _, _): (_, Option<DateTime<Utc>>, _, _) =
        sqlx::query_as::<_, (String, Option<DateTime<Utc>>, i32, Option<String>)>(
            "SELECT status, next_retry_at, retry_count, last_error FROM outbox WHERE id = $1",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .expect("ligne");
    assert!(next_retry_at.is_some(), "next_retry_at posé à l'enqueue");

    // Enqueue explicite : slug conservé.
    let id2 = svc
        .enqueue(
            "http://127.0.0.1:1/other".to_string(),
            "PUT".to_string(),
            Some(json!({"X-Trace": "t"})),
            None,
            Some("svc".to_string()),
            Some(json!({"type": "m2m", "slug": "svc"})),
            3,
        )
        .await;
    let (slug, max_retries, headers): (String, i32, Value) =
        sqlx::query_as("SELECT target_slug, max_retries, headers FROM outbox WHERE id = $1")
            .bind(id2)
            .fetch_one(&pool)
            .await
            .expect("ligne 2");
    assert_eq!(slug, "svc");
    assert_eq!(max_retries, 3);
    assert_eq!(headers, json!({"X-Trace": "t"}));

    // SKIP LOCKED : lignes verrouillées par une transaction externe → le
    // claim n'en prend AUCUNE (deux workers ne prennent jamais le même msg).
    let mut tx = pool.begin().await.expect("tx externe");
    let _locked: Vec<i64> = sqlx::query_scalar("SELECT id FROM outbox ORDER BY id FOR UPDATE")
        .fetch_all(&mut *tx)
        .await
        .expect("lock");
    let processed = svc.process_batch_once().await;
    assert_eq!(processed, 0, "SKIP LOCKED : lignes verrouillées ignorées");
    tx.rollback().await.expect("rollback");

    // Lock relâché → le claim prend les 2 (livraison en échec réseau —
    // URL 127.0.0.1:1 refus instantané), retry_count incrémenté.
    let processed = svc.process_batch_once().await;
    assert_eq!(processed, 2, "les deux messages dus sont réclamés");

    db.teardown().await;
}

#[test]
fn test_backoff_is_30_pow2n() {
    // 30·2^(n-1) : 1→30 s, 2→60 s, 3→120 s (brief), 4→240 s.
    assert_eq!(backoff_seconds(1), BASE_BACKOFF_SECONDS);
    assert_eq!(backoff_seconds(2), BASE_BACKOFF_SECONDS * 2);
    assert_eq!(backoff_seconds(3), BASE_BACKOFF_SECONDS * 4);
    assert_eq!(backoff_seconds(4), BASE_BACKOFF_SECONDS * 8);
    // Pas d'overflow pour les grands compteur (exposant saturé).
    assert_eq!(backoff_seconds(40), BASE_BACKOFF_SECONDS * (1i64 << 31));
}

#[tokio::test]
async fn test_worker_delivers_and_marks_delivered() {
    let Some((db, pool)) = TestDb::with_migrations().await else {
        return;
    };
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/hook"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
        .mount(&server)
        .await;

    let provider = StubProvider::with_token("tok-123");
    let svc = std::sync::Arc::new(service(pool.clone(), provider.clone()));
    let id = svc
        .enqueue(
            format!("{}/hook", server.uri()),
            "POST".to_string(),
            None,
            Some(json!({"event": "test"})),
            Some("hub".to_string()),
            Some(json!({"type": "m2m", "slug": "hub"})),
            OUTBOX_DEFAULT_MAX_RETRIES,
        )
        .await;

    let processed = svc.process_batch_once().await;
    assert_eq!(processed, 1);

    // Livraison : Authorization M2M régénéré + X-Slug cible + corps JSON.
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        provider.slugs.lock().unwrap().as_slice(),
        &[Some("hub".to_string())]
    );
    let requests = server.received_requests().await.expect("requests");
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0]
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok()),
        Some("Bearer tok-123")
    );
    assert_eq!(
        requests[0]
            .headers
            .get("x-slug")
            .and_then(|v| v.to_str().ok()),
        Some("hub")
    );
    assert_eq!(&requests[0].body[..], br#"{"event":"test"}"#);

    // État : delivered + delivered_at + next_retry_at purgé.
    let (status, next_retry_at, retry_count, _): (
        String,
        Option<DateTime<Utc>>,
        i32,
        Option<String>,
    ) = sqlx::query_as(
        "SELECT status, next_retry_at, retry_count, last_error FROM outbox WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .expect("ligne");
    assert_eq!(status, "delivered");
    assert!(next_retry_at.is_none());
    assert_eq!(retry_count, 0);
    let delivered_at: Option<DateTime<Utc>> =
        sqlx::query_scalar("SELECT delivered_at FROM outbox WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .expect("delivered_at");
    assert!(delivered_at.is_some(), "delivered_at horodaté");

    // Déjà délivré → plus jamais réclamé.
    assert_eq!(svc.process_batch_once().await, 0);

    db.teardown().await;
}

#[tokio::test]
async fn test_worker_failed_after_max_retries() {
    let Some((db, pool)) = TestDb::with_migrations().await else {
        return;
    };
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(wiremock::ResponseTemplate::new(500).set_body_string("boom"))
        .mount(&server)
        .await;

    let svc = std::sync::Arc::new(service(pool.clone(), StubProvider::with_token("tok")));
    let id = svc
        .enqueue(
            format!("{}/hook", server.uri()),
            "POST".to_string(),
            None,
            Some(json!({})),
            Some("hub".to_string()),
            Some(json!({"type": "m2m", "slug": "hub"})),
            2, // max_retries injecté (brief)
        )
        .await;

    // Tentative 1 → échec HTTP 500, backoff 30·2⁰ = 30 s.
    assert_eq!(svc.process_batch_once().await, 1);
    let (status, next_retry_at, retry_count, last_error) = row(&pool, id).await;
    assert_eq!(status, "failed", "échec retryable → status failed");
    assert_eq!(retry_count, 1);
    let due_in = (next_retry_at.expect("backoff posé") - Utc::now()).num_seconds();
    assert!(
        (25..=35).contains(&due_in),
        "backoff tentative 1 = 30 s (obtenu {due_in}s)"
    );
    assert!(last_error
        .as_deref()
        .unwrap_or_default()
        .contains("HTTP 500"));

    // Tentative 2 (due forcée) → retry_count atteint max_retries → dead
    // letter : failed SANS next_retry_at, plus jamais réclamé.
    force_retry_due(&pool, id).await;
    assert_eq!(svc.process_batch_once().await, 1);
    let (status, next_retry_at, retry_count, _) = row(&pool, id).await;
    assert_eq!(status, "failed");
    assert_eq!(retry_count, 2);
    assert!(next_retry_at.is_none(), "dead letter : plus de retry");
    let hits = server.received_requests().await.expect("requests").len();
    assert_eq!(hits, 2, "exactement 2 tentatives de livraison");

    // Dead letter exclus du claim (failed ET retry_count >= max_retries).
    force_retry_due(&pool, id).await;
    assert_eq!(svc.process_batch_once().await, 0);
    let hits = server.received_requests().await.expect("requests").len();
    assert_eq!(hits, 2);

    // retry_failed : ré-enqueue (pending, compteurs remis à zéro).
    assert!(svc.retry_failed(id).await, "dead letter ré-enqueueable");
    let (status, next_retry_at, retry_count, last_error) = row(&pool, id).await;
    assert_eq!(status, "pending");
    assert_eq!(retry_count, 0);
    assert!(next_retry_at.is_some());
    assert!(last_error.is_none());
    // Pas failed → retry_failed refuse.
    assert!(!svc.retry_failed(id).await);
    // Id inconnu → false.
    assert!(!svc.retry_failed(999_999).await);

    db.teardown().await;
}

#[tokio::test]
async fn test_stale_in_progress_reclaimed() {
    let Some((db, pool)) = TestDb::with_migrations().await else {
        return;
    };
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(wiremock::ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let svc = std::sync::Arc::new(service(pool.clone(), StubProvider::with_token("tok")));
    let id = svc
        .enqueue(
            format!("{}/hook", server.uri()),
            "POST".to_string(),
            None,
            None,
            Some("hub".to_string()),
            Some(json!({"type": "m2m", "slug": "hub"})),
            OUTBOX_DEFAULT_MAX_RETRIES,
        )
        .await;

    // Crash simulé : claim in_progress posé, jamais finalisé, dont le
    // heartbeat (next_retry_at = claim + 600 s) est forcé au passé.
    sqlx::query(
        "UPDATE outbox SET status = 'in_progress', \
         next_retry_at = NOW() - INTERVAL '10 seconds' WHERE id = $1",
    )
    .bind(id)
    .execute(&pool)
    .await
    .expect("état stale forcé");

    // Le claim reprend le message perdu (3ᵉ branche du WHERE) → delivered.
    assert_eq!(svc.process_batch_once().await, 1);
    let (status, _, _, _) = row(&pool, id).await;
    assert_eq!(status, "delivered", "in_progress stale repris puis livré");

    db.teardown().await;
}

#[tokio::test]
async fn test_stats_shape() {
    let Some((db, pool)) = TestDb::with_migrations().await else {
        return;
    };
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(wiremock::ResponseTemplate::new(200))
        .mount(&server)
        .await;

    let svc = std::sync::Arc::new(service(pool.clone(), StubProvider::with_token("tok")));
    // 1 delivered (mock 200), 1 failed retryable (URL refusée), 1 pending.
    let _ = svc
        .enqueue(
            format!("{}/hook", server.uri()),
            "POST".to_string(),
            None,
            None,
            Some("hub".to_string()),
            Some(json!({"type": "m2m", "slug": "hub"})),
            OUTBOX_DEFAULT_MAX_RETRIES,
        )
        .await;
    let _ = svc
        .enqueue(
            UNREACHABLE_URL.to_string(),
            "POST".to_string(),
            None,
            None,
            Some("hub".to_string()),
            Some(json!({"type": "m2m", "slug": "hub"})),
            OUTBOX_DEFAULT_MAX_RETRIES,
        )
        .await;
    let pending_id = svc
        .enqueue(
            format!("{}/later", server.uri()),
            "POST".to_string(),
            None,
            None,
            Some("hub".to_string()),
            None,
            OUTBOX_DEFAULT_MAX_RETRIES,
        )
        .await;
    // Le pending n'est PAS dû (scheduled dans le futur).
    sqlx::query("UPDATE outbox SET next_retry_at = NOW() + INTERVAL '1 hour' WHERE id = $1")
        .bind(pending_id)
        .execute(&pool)
        .await
        .expect("pending non dû");
    assert_eq!(svc.process_batch_once().await, 2);

    let stats = svc.stats().await;
    let obj = stats.as_object().expect("stats objet JSON");
    assert_eq!(
        obj.keys().collect::<Vec<_>>(),
        vec![
            "total",
            "pending",
            "in_progress",
            "delivered",
            "failed",
            "last_message_at"
        ],
        "shape exacte get_stats"
    );
    assert_eq!(stats["total"], 3);
    assert_eq!(stats["pending"], 1);
    assert_eq!(stats["in_progress"], 0);
    assert_eq!(stats["delivered"], 1);
    assert_eq!(stats["failed"], 1, "échec retryable compté failed (parité)");
    assert!(
        stats["last_message_at"].is_string(),
        "last_message_at ISO ou null"
    );

    db.teardown().await;
}

#[tokio::test]
async fn test_cleanup_respects_retention() {
    let Some((db, pool)) = TestDb::with_migrations().await else {
        return;
    };
    let svc = std::sync::Arc::new(service(pool.clone(), StubProvider::with_token("tok")));

    let now = Utc::now();
    let insert =
        |status: &str, delivered_age: Option<chrono::Duration>, created_age: chrono::Duration| {
            let status = status.to_string();
            let pool = pool.clone();
            let delivered_at = delivered_age.map(|d| now - d);
            let created_at = now - created_age;
            async move {
                sqlx::query(
                    "INSERT INTO outbox (target_url, status, created_at, delivered_at) \
                 VALUES ($1, $2, $3, $4)",
                )
                .bind("http://127.0.0.1:1/x")
                .bind(&status)
                .bind(created_at)
                .bind(delivered_at)
                .execute(&pool)
                .await
                .expect("insert retention")
            }
        };

    // delivered : purgé au-delà de 7 jours, conservé en dessous.
    insert(
        "delivered",
        Some(chrono::Duration::days(DELIVERED_RETENTION_DAYS + 1)),
        chrono::Duration::days(8),
    )
    .await;
    insert(
        "delivered",
        Some(chrono::Duration::days(DELIVERED_RETENTION_DAYS - 1)),
        chrono::Duration::days(6),
    )
    .await;
    // failed : purgé au-delà de 30 jours (selon created_at), conservé en dessous.
    insert(
        "failed",
        None,
        chrono::Duration::days(FAILED_RETENTION_DAYS + 1),
    )
    .await;
    insert(
        "failed",
        None,
        chrono::Duration::days(FAILED_RETENTION_DAYS - 1),
    )
    .await;
    // pending : jamais purgé, même très vieux.
    insert("pending", None, chrono::Duration::days(100)).await;

    let deleted = svc.cleanup_old().await;
    assert_eq!(deleted, 2, "1 delivered > 7 j + 1 failed > 30 j");
    let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM outbox")
        .fetch_one(&pool)
        .await
        .expect("count");
    assert_eq!(remaining, 3);

    db.teardown().await;
}

#[tokio::test]
async fn test_worker_start_stop_mechanics() {
    let Some((db, pool)) = TestDb::with_migrations().await else {
        return;
    };
    let svc = std::sync::Arc::new(service(pool.clone(), StubProvider::with_token("tok")));

    // Démarrage + arrêt gracieux (< 1 s — aucune livraison dans la fenêtre,
    // le worker Dort 5 s avant son premier batch, parité sleep-then-process).
    let handle = tokio::runtime::Handle::current();
    svc.clone().start_worker(&handle);
    svc.stop_worker().await;

    // Restart possible après arrêt.
    svc.clone().start_worker(&handle);
    svc.stop_worker().await;

    db.teardown().await;
}

// ---------------------------------------------------------------------------
// I1 — observabilité : échecs DB LOGGÉS (warn) dans stats/retry/cleanup.
// Panne simulée = pool fermé (toute requête → Err immédiat) ; les warns sont
// capturés via un dispatcher tracing thread-local (runtime current_thread).
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct CaptureWriter(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for CaptureWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn test_admin_queries_log_db_failure() {
    let Some((db, pool)) = TestDb::with_migrations().await else {
        return;
    };
    pool.close().await; // panne DB simulée : toute requête échoue instantanément
    let svc = std::sync::Arc::new(service(pool.clone(), StubProvider::with_token("tok")));

    let buffer = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
    let writer_buf = buffer.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || CaptureWriter(writer_buf.clone()))
        .with_ansi(false)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    // stats() : shape inchangée (zéros, mode dégradé) MAIS chaque requête en
    // échec émet un warn — les zéros silencieux ne masquent plus la panne.
    let stats = svc.stats().await;
    assert_eq!(stats["total"], 0, "shape préservée en panne DB");
    assert_eq!(stats["delivered"], 0);
    assert_eq!(stats["last_message_at"], Value::Null);
    assert_eq!(
        svc.cleanup_old().await,
        0,
        "cleanup : 0 supprimé, pas de panic"
    );
    assert!(!svc.retry_failed(1).await, "retry : false, pas de panic");

    let text = String::from_utf8_lossy(&buffer.lock().unwrap()).to_string();
    let stats_warns = text.matches("Outbox stats:").count();
    assert!(
        stats_warns >= 3,
        "les 3 requêtes de stats() en échec doivent chacune émettre un warn \
         (trouvé {stats_warns}) : {text}"
    );
    assert!(
        text.contains("purge impossible"),
        "cleanup_old doit logger son échec DB : {text}"
    );
    assert!(
        text.contains("lecture statut impossible"),
        "retry_failed doit logger son échec DB : {text}"
    );

    db.teardown().await;
}
