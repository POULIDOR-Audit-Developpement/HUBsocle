// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

//! Routes socle — parité stricte avec `hub_socle/routes/core.py` (+ les
//! routes M2M de `routes/m2m.py`, montées ici faute de router dédié en v1) :
//! santé, version, config, rôles, M2M/discovery, outbox admin, migrations.
//!
//! Les gates d'auth suivent le pattern bénit G3 : `Extension(require_role(
//! min))` en `route_layer` + extracteur [`RoleGuard`] (fail-closed), et
//! [`ServiceAccountGuard`] pour `/api/service-only`. L'`Extension(Arc<
//! HubAuth>)` globale est posée par [`crate::app::create_router`].

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use tracing::error;

use crate::auth::{
    require_role, require_service_account, HubUser, RoleGuard, RoleLevel, ServiceAccountGuard,
};
use crate::m2m::{registry_discovery::Service, ResponseFormat};
use crate::state::AppState;

/// Routeurs socle montés par [`crate::app::create_router`] (ordre : core →
/// backup Task 9 → extra applicatif).
pub fn core_router(state: Arc<AppState>) -> Router {
    Router::new()
        // --- Public (core.py) -------------------------------------------------
        .route("/api/health", get(health))
        .route("/api/health/detailed", get(health_detailed))
        .route("/api/health/hub/jwks", get(health_jwks))
        .route("/api/version", get(version))
        .route("/api/config", get(config))
        .route("/api/public", get(public_endpoint))
        // --- Protégé ----------------------------------------------------------
        .route("/api/protected", get(protected_endpoint))
        .route("/api/me", get(me))
        .route("/api/apps/discover", get(apps_discover))
        // --- Rôles (gates explicites, fail-closed) -----------------------------
        .route(
            "/api/viewer-only",
            get(viewer_only).route_layer(Extension(require_role(RoleLevel::VIEWER))),
        )
        .route(
            "/api/user-only",
            get(user_only).route_layer(Extension(require_role(RoleLevel::USER))),
        )
        .route(
            "/api/manager-only",
            get(manager_only).route_layer(Extension(require_role(RoleLevel::MANAGER))),
        )
        .route(
            "/api/admin-only",
            get(admin_only).route_layer(Extension(require_role(RoleLevel::ADMIN))),
        )
        .route(
            "/api/service-only",
            get(service_only).route_layer(Extension(require_service_account())),
        )
        // --- Admin : M2M / outbox / migrations ---------------------------------
        .route(
            "/api/health/hub/jwks/refresh",
            post(health_jwks_refresh).route_layer(Extension(require_role(RoleLevel::ADMIN))),
        )
        .route(
            "/api/m2m/status",
            get(m2m_status).route_layer(Extension(require_role(RoleLevel::ADMIN))),
        )
        .route(
            "/api/m2m/discover",
            get(m2m_discover).route_layer(Extension(require_role(RoleLevel::ADMIN))),
        )
        .route(
            "/api/m2m/call/{service_slug}",
            post(m2m_call).route_layer(Extension(require_role(RoleLevel::ADMIN))),
        )
        .route(
            "/api/outbox/stats",
            get(outbox_stats).route_layer(Extension(require_role(RoleLevel::ADMIN))),
        )
        .route(
            "/api/outbox/{msg_id}/retry",
            post(outbox_retry).route_layer(Extension(require_role(RoleLevel::ADMIN))),
        )
        .route(
            "/api/outbox/cleanup",
            post(outbox_cleanup).route_layer(Extension(require_role(RoleLevel::ADMIN))),
        )
        .route(
            "/api/migrations",
            get(migrations).route_layer(Extension(require_role(RoleLevel::ADMIN))),
        )
        .with_state(state)
}

// ---------------------------------------------------------------------------
// Helpers réponses
// ---------------------------------------------------------------------------

fn detail_response(status: StatusCode, detail: String) -> Response {
    (status, Json(json!({ "detail": detail }))).into_response()
}

fn app_slug(state: &AppState) -> String {
    state.cfg.app_slug.clone()
}

// ---------------------------------------------------------------------------
// Santé (core.py:26-133)
// ---------------------------------------------------------------------------

async fn health(State(state): State<Arc<AppState>>) -> Json<Value> {
    // Santé véridique (parité routes/core.py) : enregistrée ET canal M2M
    // disponible — un mint refusé (403 SA désactivé, 401) ne doit pas se
    // dire « connecté » (faux vert Hub strict).
    let hub_connected =
        state.is_registered.load(Ordering::Relaxed) && !state.m2m.is_m2m_unavailable();
    Json(json!({
        "status": "healthy",
        "app": state.cfg.app_slug,
        "version": state.cfg.app_version(),
        "socle_version": state.cfg.app_socle_target,
        "timestamp": state.clock.now_utc().to_rfc3339(),
        "uptime_seconds": state.started_at.elapsed().as_secs_f64(),
        "hub_connected": hub_connected,
    }))
}

async fn health_detailed(State(state): State<Arc<AppState>>) -> Json<Value> {
    let now = state.clock.now_utc();
    let uptime_seconds = state.started_at.elapsed().as_secs_f64();
    let registered = state.is_registered.load(Ordering::Relaxed);
    // Connexion Hub véridique : enregistrée ET canal M2M disponible (les
    // gates ci-dessous — IS_SHARED, découverte — restent sur `registered`).
    let connected = registered && !state.m2m.is_m2m_unavailable();

    // État de la connexion Hub — can_authenticate = jwks_available (parité
    // bool(hub_auth._jwks_available), lecture du statut sérialisable).
    let jwks_status = state.auth.jwks_cache_status();
    let can_authenticate = jwks_status
        .get("jwks_available")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    // Token M2M vérifié uniquement en mode partagé enregistré ; exception
    // Python avalée → None (Rust : Err → null).
    let m2m_token_available = if state.cfg.is_shared && registered {
        state.m2m.get_token().await.ok().map(|_| true)
    } else {
        None
    };

    // Services découverts — lecture LIVE tant que l'app est enregistrée ;
    // fallback = compteur figé au démarrage (app.state) si la live est vide.
    let mut discovered_count: usize = 0;
    let mut services_json: Vec<Value> = Vec::new();
    if registered {
        let services = state.m2m.discover().await;
        discovered_count = services.len();
        services_json = services
            .iter()
            .take(10)
            .map(|s| json!({"slug": s.slug, "status": s.status, "is_healthy": s.is_healthy}))
            .collect();
        if discovered_count == 0 {
            discovered_count = state.discovered_services_count.load(Ordering::Relaxed) as usize;
        }
    }
    let services_cache_age = state
        .m2m
        .discovered_fetched_at()
        .map(|at| (now - at).num_seconds());

    Json(json!({
        "status": if connected { "healthy" } else { "degraded" },
        "app": {
            "slug": state.cfg.app_slug,
            "name": state.cfg.app_name,
            "version": state.cfg.app_version(),
        },
        "timestamp": now.to_rfc3339(),
        "uptime_seconds": uptime_seconds,
        "hub": {
            "connected": connected,
            "can_authenticate": can_authenticate,
            "m2m_token_available": m2m_token_available,
            "api_url": state.cfg.hub_api_url(),
        },
        "services": {
            "discovered_count": discovered_count,
            "cache_age_seconds": services_cache_age,
            "services": services_json,
        },
        "outbox": state.outbox.stats().await,
        "jwks_cache": jwks_status,
        "config": {
            "is_shared": state.cfg.is_shared,
            "debug": state.cfg.debug,
        },
    }))
}

async fn health_jwks(State(state): State<Arc<AppState>>) -> Json<Value> {
    Json(state.auth.jwks_cache_status())
}

async fn health_jwks_refresh(State(state): State<Arc<AppState>>, _guard: RoleGuard) -> Json<Value> {
    Json(state.auth.refresh_jwks_cache().await)
}

// ---------------------------------------------------------------------------
// Version / config (core.py:153-171)
// ---------------------------------------------------------------------------

async fn version(State(state): State<Arc<AppState>>) -> Json<Value> {
    Json(json!({
        "version": state.cfg.app_version(),
        "socle_version": state.cfg.app_socle_target,
        "app": state.cfg.app_slug,
        "name": state.cfg.app_name,
    }))
}

async fn config(State(state): State<Arc<AppState>>) -> Json<Value> {
    Json(json!({
        "app_slug": state.cfg.app_slug,
        "app_name": state.cfg.app_name,
        "hub_frontend_url": state.cfg.hub_frontend_url(),
        "hub_api_url": state.cfg.hub_api_url(),
        "api_url": state.cfg.api_url(),
    }))
}

// ---------------------------------------------------------------------------
// Endpoints de rôles (core.py:174-218) — shapes exactes
// ---------------------------------------------------------------------------

async fn public_endpoint() -> Json<Value> {
    Json(json!({
        "message": "Cet endpoint est accessible à tous",
        "authenticated": false,
    }))
}

async fn protected_endpoint(State(state): State<Arc<AppState>>, user: HubUser) -> Json<Value> {
    Json(json!({
        "message": "Bienvenue ! Vous êtes authentifié.",
        "user": user.user.sub,
        "app_role": user.user.get_app_role(&app_slug(&state)),
        "token_type": user.user.token_type,
    }))
}

async fn me(State(state): State<Arc<AppState>>, user: HubUser) -> Json<Value> {
    // Parité response_model UserInfo {username, app_role, is_service_account}.
    Json(json!({
        "username": user.user.sub,
        "app_role": user.user.get_app_role(&app_slug(&state)),
        "is_service_account": user.user.is_service_account(),
    }))
}

/// Shape commune des endpoints rôles (viewer/user/manager/admin) :
/// `{"message", "user", "role"}`.
async fn role_endpoint(state: &AppState, guard: &RoleGuard, message: &str) -> Json<Value> {
    let user = guard.payload();
    Json(json!({
        "message": message,
        "user": user.sub,
        "role": user.get_app_role(&app_slug(state)),
    }))
}

async fn viewer_only(State(state): State<Arc<AppState>>, guard: RoleGuard) -> Json<Value> {
    role_endpoint(&state, &guard, "Accès viewer accordé").await
}

async fn user_only(State(state): State<Arc<AppState>>, guard: RoleGuard) -> Json<Value> {
    role_endpoint(&state, &guard, "Accès user accordé").await
}

async fn manager_only(State(state): State<Arc<AppState>>, guard: RoleGuard) -> Json<Value> {
    role_endpoint(&state, &guard, "Accès manager accordé").await
}

async fn admin_only(State(state): State<Arc<AppState>>, guard: RoleGuard) -> Json<Value> {
    role_endpoint(&state, &guard, "Accès admin accordé").await
}

async fn service_only(
    State(_state): State<Arc<AppState>>,
    guard: ServiceAccountGuard,
) -> Json<Value> {
    let user = guard.payload();
    Json(json!({
        "message": "Accès service account accordé",
        "service": user.sub,
        "token_type": user.token_type,
    }))
}

// ---------------------------------------------------------------------------
// M2M / discovery (routes/m2m.py)
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct DiscoverQuery {
    #[serde(default)]
    force_refresh: Option<bool>,
}

async fn m2m_status(State(state): State<Arc<AppState>>, _guard: RoleGuard) -> Json<Value> {
    // Parité hub_client.is_registered : l'état de register effectif
    // (credentials présentes).
    let registered = state.registry.credentials().is_some();
    let mut token = None;
    let mut error = None;
    if registered {
        match state.m2m.get_token().await {
            Ok(token_m2m) => token = Some(token_m2m),
            Err(err) => error = Some(err.to_string()),
        }
    }
    let client_id = state.registry.credentials().map(|c| c.client_id);
    // Parité f"{token[:20]}...{token[-10:]}" (aucun token complet en log/réponse).
    let token_preview = token.as_ref().map(|t| {
        let chars: Vec<char> = t.chars().collect();
        let head: String = chars.iter().take(20).collect();
        let tail: String = chars.iter().rev().take(10).rev().collect();
        format!("{head}...{tail}")
    });
    Json(json!({
        "registered": registered,
        "client_id": client_id,
        "can_get_token": token.is_some(),
        "token_preview": token_preview,
        "error": error,
    }))
}

/// Représentation publique d'un service (parité DiscoveredServiceResponse).
fn public_service_json(s: &Service) -> Value {
    json!({
        "slug": s.slug,
        "name": s.name,
        "description": s.description,
        "api_url": s.api_url,
        "frontend_url": s.frontend_url,
        "version": s.version,
        "status": s.status,
        "is_healthy": s.is_healthy,
    })
}

/// Représentation technique complète (parité DiscoveredServiceDetailResponse,
/// routes/m2m.py:125-150).
fn detailed_service_json(s: &Service) -> Value {
    json!({
        "slug": s.slug,
        "name": s.name,
        "description": s.description,
        "ip": s.ip,
        "api_url": s.api_url,
        "api_port": s.api_port,
        "frontend_url": s.frontend_url,
        "frontend_port": s.frontend_port,
        "version": s.version,
        "registered_at": s.registered_at,
        "last_seen": s.last_seen,
        "status": s.status,
        "is_healthy": s.is_healthy,
        "is_shared": s.is_shared,
    })
}

async fn apps_discover(
    State(state): State<Arc<AppState>>,
    _user: HubUser,
    Query(query): Query<DiscoverQuery>,
) -> Json<Value> {
    let services = if query.force_refresh.unwrap_or(false) {
        state.m2m.discover_force().await
    } else {
        state.m2m.discover().await
    };
    let cached_at = state.m2m.discovered_fetched_at().map(|t| t.to_rfc3339());
    Json(json!({
        "count": services.len(),
        "services": services.iter().map(public_service_json).collect::<Vec<_>>(),
        "cached_at": cached_at,
    }))
}

async fn m2m_discover(
    State(state): State<Arc<AppState>>,
    _guard: RoleGuard,
    Query(query): Query<DiscoverQuery>,
) -> Json<Value> {
    let services = if query.force_refresh.unwrap_or(false) {
        state.m2m.discover_force().await
    } else {
        state.m2m.discover().await
    };
    let cached_at = state.m2m.discovered_fetched_at().map(|t| t.to_rfc3339());
    Json(json!({
        "count": services.len(),
        "services": services.iter().map(detailed_service_json).collect::<Vec<_>>(),
        "cached_at": cached_at,
    }))
}

#[derive(Debug, Deserialize)]
struct CallQuery {
    endpoint: String,
    #[serde(default)]
    method: Option<String>,
}

async fn m2m_call(
    State(state): State<Arc<AppState>>,
    _guard: RoleGuard,
    Path(service_slug): Path<String>,
    Query(query): Query<CallQuery>,
) -> Response {
    // Vérifier que le service existe (parité routes/m2m.py:181-186).
    let Some(service) = state.m2m.get_service_by_slug(&service_slug).await else {
        return detail_response(
            StatusCode::NOT_FOUND,
            format!("Service '{service_slug}' non trouvé parmi les services partagés"),
        );
    };
    let method = query
        .method
        .unwrap_or_else(|| "GET".to_string())
        .to_uppercase();
    // Timeout par défaut de call_discovered_service : 30 s (hub_client.py:1154).
    match state
        .m2m
        .call_discovered_service(
            &service_slug,
            &query.endpoint,
            &method,
            Duration::from_secs(30),
            ResponseFormat::Json,
            None,
        )
        .await
    {
        Ok(response) => Json(json!({
            "success": true,
            "service": {"slug": service.slug, "api_url": service.api_url},
            "endpoint": query.endpoint,
            "method": method,
            "response": response.json.unwrap_or(Value::Null),
        }))
        .into_response(),
        Err(err) => {
            error!("❌ Erreur appel service {service_slug}: {err}");
            detail_response(
                StatusCode::BAD_GATEWAY,
                format!("Erreur lors de l'appel au service '{service_slug}': {err}"),
            )
        }
    }
}

// ---------------------------------------------------------------------------
// Outbox admin (core.py:221-237)
// ---------------------------------------------------------------------------

async fn outbox_stats(State(state): State<Arc<AppState>>, _guard: RoleGuard) -> Json<Value> {
    Json(state.outbox.stats().await)
}

async fn outbox_retry(
    State(state): State<Arc<AppState>>,
    _guard: RoleGuard,
    Path(msg_id): Path<i64>,
) -> Response {
    if state.outbox.retry_failed(msg_id).await {
        Json(json!({
            "success": true,
            "message": format!("Message #{msg_id} remis en file d'attente"),
        }))
        .into_response()
    } else {
        detail_response(
            StatusCode::NOT_FOUND,
            format!("Message #{msg_id} introuvable ou pas en échec"),
        )
    }
}

async fn outbox_cleanup(State(state): State<Arc<AppState>>, _guard: RoleGuard) -> Json<Value> {
    state.outbox.cleanup_old().await;
    Json(json!({ "success": true, "message": "Nettoyage effectué" }))
}

// ---------------------------------------------------------------------------
// Migrations (core.py:240-264)
// ---------------------------------------------------------------------------

#[derive(Debug, sqlx::FromRow)]
struct MigrationRow {
    version: String,
    filename: String,
    /// NB : la colonne est `TIMESTAMP` SANS timezone (runner G3, parité
    /// `TIMESTAMP DEFAULT CURRENT_TIMESTAMP`) — `DateTime<Utc>` (TIMESTAMPTZ
    /// côté sqlx) est rejeté au décodage ; on lit en naive et on affirme
    /// l'UTC (convention parc).
    applied_at: chrono::NaiveDateTime,
}

async fn migrations(State(state): State<Arc<AppState>>, _guard: RoleGuard) -> Response {
    match sqlx::query_as::<_, MigrationRow>(
        "SELECT version, filename, applied_at FROM schema_migrations ORDER BY version",
    )
    .fetch_all(&state.pool)
    .await
    {
        Ok(rows) => Json(json!({
            "count": rows.len(),
            "migrations": rows
                .iter()
                .map(|row| json!({
                    "version": row.version,
                    "filename": row.filename,
                    "applied_at": row.applied_at.and_utc().to_rfc3339(),
                }))
                .collect::<Vec<_>>(),
        }))
        .into_response(),
        Err(err) => {
            error!("❌ Lecture schema_migrations impossible: {err}");
            detail_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Lecture des migrations impossible : {err}"),
            )
        }
    }
}

// ---------------------------------------------------------------------------
// (Fin — shapes exactes = routes/core.py + routes/m2m.py)
// ---------------------------------------------------------------------------
