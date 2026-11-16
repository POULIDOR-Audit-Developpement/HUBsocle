// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

//! Transactional Outbox — garantie de livraison des appels M2M.
//!
//! Parité stricte avec `hub_socle/outbox.py` :
//! - un appel M2M en échec (5xx/erreur réseau, écritures uniquement) est
//!   écrit dans la table `outbox` via [`m2m::GuaranteeSink`] ;
//! - un worker asynchrone lit les messages dus toutes les
//!   [`POLL_INTERVAL_SECONDS`] (lot de [`BATCH_SIZE`]) et tente la livraison
//!   HTTP (timeout [`DELIVERY_TIMEOUT_SECONDS`]) ;
//! - claim `FOR UPDATE SKIP LOCKED` : deux workers ne prennent jamais le
//!   même message ; le claim pose `in_progress` + heartbeat
//!   `next_retry_at = now + IN_PROGRESS_STALE_SECONDS` (un worker crashé
//!   pendant la livraison est repris au prochain lot) ;
//! - échec → `retry_count+1`, backoff `BASE_BACKOFF·2^(retry_count-1)`
//!   (30 s, 60 s, 120 s… max ~17 h) ; `retry_count ≥ max_retries` → dead
//!   letter `failed` sans `next_retry_at` ;
//! - retention : delivered purgé après 7 jours, failed après 30 jours.
//!
//! Auth de livraison : [`m2m::AuthProvider`] régénère un token frais au
//! moment de la livraison quand `auth_context.type == "m2m"` (le token
//! stocké serait expiré — parité `_outbox_auth_provider`).
//!
//! Aucune nouvelle infrastructure : PostgreSQL (sqlx) + HTTP (reqwest).

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::{HeaderMap, HeaderName, HeaderValue};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde_json::{json, Value};
use sqlx::postgres::PgPool;
use sqlx::FromRow;
use tracing::{debug, error, info, warn};

use crate::m2m::{AuthProvider, GuaranteeSink};
use crate::registry::{build_http_client, Clock, SystemClock};

// ---------------------------------------------------------------------------
// Constantes de parité (copiées du socle, verbatim)
// ---------------------------------------------------------------------------

/// Intervalle de sondage du worker (secondes) — parité `POLL_INTERVAL = 5`.
pub const POLL_INTERVAL_SECONDS: u64 = 5;
/// Taille max d'un lot — parité `BATCH_SIZE = 50`.
pub const BATCH_SIZE: i64 = 50;
/// Durée de validité d'un claim `in_progress` (secondes) — parité
/// `IN_PROGRESS_STALE_SECONDS = 600` : au-delà, le message est réputé perdu
/// par un crash/restart et repris par le worker (couvre le pire cas d'une
/// livraison légitime : timeout HTTP 30 s, avec marge confortable).
pub const IN_PROGRESS_STALE_SECONDS: i64 = 600;
/// Base du backoff exponentiel (secondes) — parité `BASE_BACKOFF = 30`.
pub const BASE_BACKOFF_SECONDS: i64 = 30;
/// Retention des messages délivrés (jours) — parité
/// `DELIVERED_RETENTION_DAYS = 7`.
pub const DELIVERED_RETENTION_DAYS: i64 = 7;
/// Retention des dead letters (jours) — parité
/// `FAILED_RETENTION_DAYS = 30`.
pub const FAILED_RETENTION_DAYS: i64 = 30;
/// Timeout HTTP d'une livraison (secondes) — parité
/// `httpx.AsyncClient(timeout=30.0)`.
pub const DELIVERY_TIMEOUT_SECONDS: u64 = 30;

/// Backoff exponentiel de parité : `30·2^(retry_count-1)` — 1→30 s, 2→60 s,
/// 3→120 s… Exposant saturé (aucun overflow ; le plafond effectif ~17 h
/// vient de `max_retries=10` : 30·2⁹ ≈ 4,3 h, comme le socle).
pub fn backoff_seconds(retry_count: i32) -> i64 {
    let exponent = retry_count.saturating_sub(1).clamp(0, 31);
    BASE_BACKOFF_SECONDS.wrapping_mul(1i64 << exponent)
}

// ---------------------------------------------------------------------------
// Ligne outbox
// ---------------------------------------------------------------------------

#[derive(Debug, FromRow)]
struct OutboxRow {
    id: i64,
    target_url: String,
    target_slug: Option<String>,
    method: String,
    headers: Option<Value>,
    payload: Option<Value>,
    auth_context: Option<Value>,
    retry_count: i32,
    max_retries: i32,
}

/// Claim des messages dus — port verbatim de `_fetch_pending_stmt` :
/// 1. pending/failed dont le retry est dû ;
/// 2. in_progress dont le claim (heartbeat) est expiré — si le worker crash
///    avant la fin de la livraison, le message est repris ici au lieu d'être
///    perdu ; `FOR UPDATE SKIP LOCKED` : deux workers ne prennent jamais le
///    même message.
const CLAIM_PENDING_SQL: &str = "\
SELECT id, target_url, target_slug, method, headers, payload, auth_context, \
retry_count, max_retries \
FROM outbox \
WHERE (status = 'pending' AND next_retry_at <= $1) \
   OR (status = 'failed' AND next_retry_at <= $1 AND retry_count < max_retries) \
   OR (status = 'in_progress' AND next_retry_at <= $1) \
ORDER BY created_at ASC \
LIMIT $2 \
FOR UPDATE SKIP LOCKED";

// ---------------------------------------------------------------------------
// OutboxService
// ---------------------------------------------------------------------------

/// Service outbox : file d'attente persistante rejouée par le worker. Est
/// lui-même le [`GuaranteeSink`] branché sur M2M (un seul type, un seul
/// assemblage — ruling Task 7).
pub struct OutboxService {
    pool: PgPool,
    auth_provider: Arc<dyn AuthProvider>,
    /// Horloge injectable (tests : états dus/stales sans sleep réel).
    clock: Arc<dyn Clock>,
    http: reqwest::Client,
    worker: Mutex<Option<WorkerHandle>>,
}

struct WorkerHandle {
    stop: tokio::sync::watch::Sender<bool>,
    join: tokio::task::JoinHandle<()>,
}

impl OutboxService {
    /// Nouveau service branché sur un pool PostgreSQL et un fournisseur
    /// d'authentification de livraison (implémentation socle : M2M).
    pub fn new(pool: PgPool, auth_provider: Arc<dyn AuthProvider>) -> OutboxService {
        OutboxService {
            pool,
            auth_provider,
            clock: Arc::new(SystemClock),
            http: build_http_client(),
            worker: Mutex::new(None),
        }
    }

    /// Injection de l'horloge (tests : backoff/claims sans sleep réel).
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> OutboxService {
        self.clock = clock;
        self
    }

    fn lock_worker(&self) -> MutexGuard<'_, Option<WorkerHandle>> {
        self.worker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn now(&self) -> DateTime<Utc> {
        self.clock.now_utc()
    }

    // -- worker ---------------------------------------------------------------

    /// Démarre le worker de fond (idempotent : no-op si déjà vivant). Le lot
    /// est traité toutes les [`POLL_INTERVAL_SECONDS`] — parité :
    /// sleep AVANT le premier traitement.
    pub fn start_worker(self: Arc<Self>, handle: &tokio::runtime::Handle) {
        let mut guard = self.lock_worker();
        if guard.as_ref().is_some_and(|w| !w.join.is_finished()) {
            debug!("Outbox worker déjà actif — no-op");
            return;
        }
        let (stop, stop_rx) = tokio::sync::watch::channel(false);
        let join = handle.spawn(self.clone().worker_loop(stop_rx));
        *guard = Some(WorkerHandle { stop, join });
    }

    /// Arrêt gracieux : signal + attente de la fin de la boucle (parité
    /// `stop_worker` : cancel + await).
    pub async fn stop_worker(&self) {
        let handle = self.lock_worker().take();
        if let Some(handle) = handle {
            let _ = handle.stop.send(true);
            let _ = handle.join.await;
        }
    }

    /// Boucle du worker — parité `_worker_loop` : sleep POLL_INTERVAL puis
    /// traitement, erreurs absorbées (jamais de panic), arrêt propre.
    async fn worker_loop(self: Arc<Self>, mut stop_rx: tokio::sync::watch::Receiver<bool>) {
        info!("🚀 Outbox worker started");
        loop {
            tokio::select! {
                () = tokio::time::sleep(Duration::from_secs(POLL_INTERVAL_SECONDS)) => {}
                changed = stop_rx.changed() => {
                    // Sender droppé (service détruit) ou flag posé → arrêt.
                    if changed.is_err() || *stop_rx.borrow_and_update() {
                        break;
                    }
                }
            }
            if *stop_rx.borrow_and_update() {
                break;
            }
            let processed = self.process_batch_once().await;
            if processed > 0 {
                debug!("📦 Outbox batch : {processed} message(s) traité(s)");
            }
        }
        info!("🛑 Outbox worker stopped");
    }

    /// Traite UN lot de messages dus (claim → livraison → finalisation).
    /// Public figé pour les tests (le worker l'appelle à chaque tick) et
    /// réutilisable manuellement. Retourne le nombre de messages traités.
    pub async fn process_batch_once(&self) -> usize {
        let now = self.now();
        let mut tx = match self.pool.begin().await {
            Ok(tx) => tx,
            Err(err) => {
                error!("❌ Outbox worker: BEGIN impossible: {err}");
                return 0;
            }
        };
        let messages: Vec<OutboxRow> = match sqlx::query_as::<_, OutboxRow>(CLAIM_PENDING_SQL)
            .bind(now)
            .bind(BATCH_SIZE)
            .fetch_all(&mut *tx)
            .await
        {
            Ok(rows) => rows,
            Err(err) => {
                error!("❌ Outbox worker: claim impossible: {err}");
                return 0;
            }
        };
        if messages.is_empty() {
            return 0;
        }

        let claim_until = now + ChronoDuration::seconds(IN_PROGRESS_STALE_SECONDS);
        let mut processed: usize = 0;
        for msg in messages {
            // Claim : in_progress + next_retry_at repoussé (heartbeat). Si le
            // worker crash pendant la livraison, le message est repris par le
            // prochain batch dès que le claim expire.
            if let Err(err) = sqlx::query(
                "UPDATE outbox SET status = 'in_progress', next_retry_at = $1 WHERE id = $2",
            )
            .bind(claim_until)
            .bind(msg.id)
            .execute(&mut *tx)
            .await
            {
                error!("❌ Outbox #{}: claim impossible: {err}", msg.id);
                continue;
            }

            let slug = msg.target_slug.as_deref().unwrap_or("unknown");
            let (delivered, last_error) = self.deliver(&msg).await;

            if delivered {
                info!("✅ Outbox #{} delivered to {slug}", msg.id);
                if let Err(err) = sqlx::query(
                    "UPDATE outbox SET status = 'delivered', delivered_at = $1, \
                     next_retry_at = NULL WHERE id = $2",
                )
                .bind(now)
                .bind(msg.id)
                .execute(&mut *tx)
                .await
                {
                    error!(
                        "❌ Outbox #{}: finalisation delivered impossible: {err}",
                        msg.id
                    );
                    continue;
                }
            } else {
                let retry_count = msg.retry_count.saturating_add(1);
                if retry_count >= msg.max_retries {
                    error!(
                        "❌ Outbox #{} to {slug} dead letter after {} attempts: {}",
                        msg.id,
                        msg.max_retries,
                        last_error.as_deref().unwrap_or("?")
                    );
                    if let Err(err) = sqlx::query(
                        "UPDATE outbox SET status = 'failed', retry_count = $1, \
                         next_retry_at = NULL, last_error = $2 WHERE id = $3",
                    )
                    .bind(retry_count)
                    .bind(&last_error)
                    .bind(msg.id)
                    .execute(&mut *tx)
                    .await
                    {
                        error!(
                            "❌ Outbox #{}: finalisation failed impossible: {err}",
                            msg.id
                        );
                        continue;
                    }
                } else {
                    let backoff = backoff_seconds(retry_count);
                    info!(
                        "🔄 Outbox #{} to {slug} retry in {backoff}s \
                         (attempt {retry_count}/{})",
                        msg.id, msg.max_retries
                    );
                    if let Err(err) = sqlx::query(
                        "UPDATE outbox SET status = 'failed', retry_count = $1, \
                         next_retry_at = $2, last_error = $3 WHERE id = $4",
                    )
                    .bind(retry_count)
                    .bind(now + ChronoDuration::seconds(backoff))
                    .bind(&last_error)
                    .bind(msg.id)
                    .execute(&mut *tx)
                    .await
                    {
                        error!(
                            "❌ Outbox #{}: finalisation retry impossible: {err}",
                            msg.id
                        );
                        continue;
                    }
                }
            }
            processed += 1;
        }

        if let Err(err) = tx.commit().await {
            error!("❌ Outbox worker: COMMIT impossible: {err}");
            return 0;
        }
        processed
    }

    // -- livraison -------------------------------------------------------------

    /// Tente la livraison HTTP d'un message. `(delivered, last_error)` —
    /// parité `_deliver` : 2xx → succès ; statut d'erreur →
    /// `last_error = "HTTP {status}: {corps[:200]}"` ; erreur réseau →
    /// `last_error = "RequestError: …"`.
    async fn deliver(&self, msg: &OutboxRow) -> (bool, Option<String>) {
        let mut headers = HeaderMap::new();
        for (key, value) in msg
            .headers
            .as_ref()
            .unwrap_or(&json!({}))
            .as_object()
            .into_iter()
            .flatten()
        {
            push_header(&mut headers, key, value);
        }

        // Auth régénérée à la livraison (le token stocké serait expiré).
        if msg
            .auth_context
            .as_ref()
            .and_then(|ctx| ctx.get("type").and_then(Value::as_str))
            == Some("m2m")
        {
            let slug = msg
                .auth_context
                .as_ref()
                .and_then(|ctx| ctx.get("slug").and_then(Value::as_str))
                .map(str::to_string)
                .or_else(|| msg.target_slug.clone());
            if let Some(auth_headers) = self.auth_provider.headers(slug.as_deref()).await {
                for (key, value) in auth_headers.as_object().into_iter().flatten() {
                    // Parité `headers.update(auth_headers)` : l'auth gagne.
                    push_header(&mut headers, key, value);
                }
            }
        }

        let Ok(verb) = reqwest::Method::from_bytes(msg.method.as_bytes()) else {
            warn!(
                "⚠️ Outbox #{}: méthode HTTP invalide: {}",
                msg.id, msg.method
            );
            return (
                false,
                Some(format!("méthode HTTP invalide : {}", msg.method)),
            );
        };

        let mut request = self
            .http
            .request(verb, msg.target_url.as_str())
            .timeout(Duration::from_secs(DELIVERY_TIMEOUT_SECONDS));
        if !headers.is_empty() {
            request = request.headers(headers);
        }
        if let Some(payload) = &msg.payload {
            request = request.json(payload);
        }

        match request.send().await {
            Ok(response) => {
                let status = response.status().as_u16();
                if (200..300).contains(&status) {
                    return (true, None);
                }
                let text = response.text().await.unwrap_or_default();
                warn!(
                    "⚠️ Outbox #{} HTTP {} -> {}",
                    msg.id,
                    status,
                    msg.target_slug.as_deref().unwrap_or("unknown")
                );
                (
                    false,
                    Some(format!(
                        "HTTP {status}: {}",
                        crate::m2m::truncate(&text, 200)
                    )),
                )
            }
            Err(err) => {
                warn!(
                    "⚠️ Outbox #{} network error -> {}: {err}",
                    msg.id,
                    msg.target_slug.as_deref().unwrap_or("unknown")
                );
                (false, Some(format!("RequestError: {err}")))
            }
        }
    }

    // -- admin -------------------------------------------------------------------

    /// Statistiques de la file — parité `get_stats` : shape exacte
    /// `{total, pending, in_progress, delivered, failed, last_message_at}`.
    /// Les requêtes sont tolérantes aux pannes (shape zéros, mode dégradé)
    /// mais CHAQUE échec est journalisé `warn` : des zéros silencieux ne
    /// doivent pas masquer une panne DB sur un endpoint d'observabilité.
    pub async fn stats(&self) -> Value {
        let total: i64 = match sqlx::query_scalar("SELECT COUNT(*) FROM outbox")
            .fetch_one(&self.pool)
            .await
        {
            Ok(total) => total,
            Err(err) => {
                warn!("⚠️ Outbox stats: total impossible: {err}");
                0
            }
        };
        let counts: std::collections::HashMap<String, i64> =
            match sqlx::query_as("SELECT status, COUNT(*) FROM outbox GROUP BY status")
                .fetch_all(&self.pool)
                .await
            {
                Ok(rows) => rows.into_iter().collect(),
                Err(err) => {
                    warn!("⚠️ Outbox stats: comptages par statut impossibles: {err}");
                    Default::default()
                }
            };
        let count = |status: &str| counts.get(status).copied().unwrap_or(0);
        let last: Option<DateTime<Utc>> = match sqlx::query_scalar(
            "SELECT created_at FROM outbox ORDER BY created_at DESC LIMIT 1",
        )
        .fetch_optional(&self.pool)
        .await
        {
            Ok(last) => last,
            Err(err) => {
                warn!("⚠️ Outbox stats: last_message_at impossible: {err}");
                None
            }
        };
        json!({
            "total": total,
            "pending": count("pending"),
            "in_progress": count("in_progress"),
            "delivered": count("delivered"),
            "failed": count("failed"),
            "last_message_at": last.map(|t| t.to_rfc3339()),
        })
    }

    /// Ré-enqueue une dead letter (`failed` uniquement) — parité
    /// `retry_failed_message` : status → pending, compteurs remis à zéro.
    /// `false` si le message est absent ou pas en échec.
    pub async fn retry_failed(&self, id: i64) -> bool {
        let status: Option<String> =
            match sqlx::query_scalar("SELECT status FROM outbox WHERE id = $1")
                .bind(id)
                .fetch_optional(&self.pool)
                .await
            {
                Ok(status) => status,
                Err(err) => {
                    warn!("⚠️ Outbox #{id}: lecture statut impossible (retry refusé): {err}");
                    return false;
                }
            };
        if status.as_deref() != Some("failed") {
            return false;
        }
        let result = sqlx::query(
            "UPDATE outbox SET status = 'pending', next_retry_at = $1, \
             retry_count = 0, last_error = NULL WHERE id = $2",
        )
        .bind(self.now())
        .bind(id)
        .execute(&self.pool)
        .await;
        match result {
            Ok(_) => {
                info!("🔄 Outbox #{id} re-queued for retry");
                true
            }
            Err(err) => {
                error!("❌ Outbox #{id}: ré-enqueue impossible: {err}");
                false
            }
        }
    }

    /// Purge la rétention — parité `cleanup_old_messages` : delivered dont
    /// `delivered_at` dépasse [`DELIVERED_RETENTION_DAYS`], failed dont
    /// `created_at` dépasse [`FAILED_RETENTION_DAYS`]. Retourne le nombre de
    /// messages supprimés.
    pub async fn cleanup_old(&self) -> u64 {
        let now = self.now();
        let result = sqlx::query(
            "DELETE FROM outbox \
             WHERE (status = 'delivered' AND delivered_at < $1) \
                OR (status = 'failed' AND created_at < $2)",
        )
        .bind(now - ChronoDuration::days(DELIVERED_RETENTION_DAYS))
        .bind(now - ChronoDuration::days(FAILED_RETENTION_DAYS))
        .execute(&self.pool)
        .await;
        let count = match result {
            Ok(result) => result.rows_affected(),
            Err(err) => {
                warn!("⚠️ Outbox: purge impossible: {err}");
                0
            }
        };
        if count > 0 {
            info!("🧹 Purged {count} old outbox messages");
        }
        count
    }
}

// ---------------------------------------------------------------------------
// GuaranteeSink — OutboxService EST le sink (ruling Task 7)
// ---------------------------------------------------------------------------

#[async_trait]
impl GuaranteeSink for OutboxService {
    /// Écrit un message en file (due immédiatement). Défauts de parité :
    /// `target_slug or "unknown"`, `method.upper()`, `headers or {}`
    /// (ledger G2 M4), `max_retries` tel quel (10 par défaut côté M2M).
    /// Retourne l'id généré, ou `0` si l'écriture échoue (le sink ne peut
    /// pas propager d'erreur — signature pinnée G2 ; l'échec est journalisé).
    async fn enqueue(
        &self,
        target_url: String,
        method: String,
        headers: Option<Value>,
        payload: Option<Value>,
        target_slug: Option<String>,
        auth_context: Option<Value>,
        max_retries: i32,
    ) -> i64 {
        let slug = target_slug
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unknown".to_string());
        let method = method.to_uppercase();
        let headers = headers.unwrap_or_else(|| json!({}));
        let row: std::result::Result<(i64,), sqlx::Error> = sqlx::query_as(
            "INSERT INTO outbox \
             (target_url, target_slug, method, headers, payload, auth_context, \
              max_retries, next_retry_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8) RETURNING id",
        )
        .bind(&target_url)
        .bind(&slug)
        .bind(&method)
        .bind(&headers)
        .bind(payload)
        .bind(auth_context)
        .bind(max_retries)
        .bind(self.now())
        .fetch_one(&self.pool)
        .await;
        match row {
            Ok((id,)) => {
                info!("📦 Message outbox #{id} enqueued -> {slug} ({method})");
                id
            }
            Err(err) => {
                error!("❌ Outbox: enqueue impossible ({slug} {method}): {err}");
                0
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Ajoute un en-tête JSON (clé → valeur string) au map ; clés/valeurs non
/// textuelles ignorées avec avertissement (httpx n'accepte que du str).
fn push_header(headers: &mut HeaderMap, key: &str, value: &Value) {
    let Some(value) = value.as_str() else {
        warn!("⚠️ En-tête outbox ignoré (valeur non textuelle): {key}");
        return;
    };
    match (
        HeaderName::from_bytes(key.as_bytes()),
        HeaderValue::from_str(value),
    ) {
        (Ok(name), Ok(value)) => {
            headers.insert(name, value);
        }
        _ => warn!("⚠️ En-tête outbox ignoré (clé ou valeur invalide): {key}"),
    }
}

// ---------------------------------------------------------------------------
// Tests unitaires — backoff + constantes (aucune base requise ; l'intégration
// vit dans tests/test_outbox.rs contre PostgreSQL réel + wiremock)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_backoff_30_pow2n() {
        assert_eq!(backoff_seconds(1), 30);
        assert_eq!(backoff_seconds(2), 60);
        assert_eq!(backoff_seconds(3), 120);
        assert_eq!(backoff_seconds(10), 30 * (1 << 9), "max_retries=10 ≈ 4,3 h");
        // Aucun overflow pour des compteurs déraisonnables.
        assert_eq!(backoff_seconds(0), 30, "exposant borné à 0");
        assert_eq!(backoff_seconds(i32::MAX), 30 * (1i64 << 31));
    }

    #[test]
    fn test_parity_constants() {
        // Verbatim outbox.py — toute divergence est un bug de parité.
        assert_eq!(POLL_INTERVAL_SECONDS, 5);
        assert_eq!(BATCH_SIZE, 50);
        assert_eq!(IN_PROGRESS_STALE_SECONDS, 600);
        assert_eq!(BASE_BACKOFF_SECONDS, 30);
        assert_eq!(DELIVERED_RETENTION_DAYS, 7);
        assert_eq!(FAILED_RETENTION_DAYS, 30);
        assert_eq!(DELIVERY_TIMEOUT_SECONDS, 30);
    }
}
