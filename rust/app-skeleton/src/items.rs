// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

//! Routes CRUD `/api/items` démo — miroir canari (`routes/items.py`)
//! adapté au modèle démo du socle (`hub_socle.models_core.Item`, table
//! `items` : id, title, description, is_public, owner, timestamps) :
//!
//! - `GET /api/items` : pagination (`page >= 1`, `per_page` 1..=100,
//!   défaut 20) ; visibilité — anon = publics, authentifié = publics +
//!   siens, admin = tout (extraction d'identité OPTIONNELLE : token absent
//!   → anonyme, token présent mais invalide → 401, jamais de déclassement
//!   silencieux) ;
//! - `POST /api/items` : 201, gated `require_role(USER)` ; garde métier
//!   `ITEMS_MAX_NAME_LENGTH` (Config extra, défaut 120) → 422 avec la
//!   limite dans le message (parité canari) ;
//! - `GET /api/items/{id}` : 404 propre « Item introuvable » (les items
//!   privés d'autrui répondent 404 — aucune fuite d'existence) ;
//! - `PUT` : owner ou admin (403 sinon) ;
//! - `DELETE` : 200 `{message}` puis 404 au GET suivant.
//!
//! Pattern gates (bénit G3) : `route_layer(Extension(require_role(min)))`
//! + extracteur [`RoleGuard`] sur les routes d'écriture ; le GET partageant
//! le chemin, lecture et écriture sont montées comme deux routeurs à
//! méthodes disjointes fusionnés.

use std::sync::Arc;

use axum::extract::{FromRequestParts, Path, Query, State};
use axum::http::header::AUTHORIZATION;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use tracing::error;

use hub_client::auth::{require_role, AuthError, HubAuth, RoleGuard, RoleLevel, TokenPayload};
use hub_client::state::AppState;

// ---------------------------------------------------------------------------
// Routeur — lecture (visibilité optionnelle) + écriture (gated USER)
// ---------------------------------------------------------------------------

/// Routeur items démo — à passer en `extra` à
/// [`hub_client::app::create_router`] (items démo d'abord, extras métier EN
/// DERNIER).
pub fn items_router(state: Arc<AppState>) -> Router {
    // Lecture : identité optionnelle (anon = publics). Écriture : gated
    // require_role(USER) + owner|admin vérifié dans le handler. Deux
    // routeurs à méthodes disjointes fusionnés sur les mêmes chemins.
    let read = Router::new()
        .route("/api/items", get(list_items))
        .route("/api/items/{id}", get(get_item))
        .with_state(state.clone());
    let write = Router::new()
        .route(
            "/api/items",
            post(create_item).route_layer(Extension(require_role(RoleLevel::USER))),
        )
        .route(
            "/api/items/{id}",
            axum::routing::put(update_item)
                .delete(delete_item)
                .route_layer(Extension(require_role(RoleLevel::USER))),
        )
        .with_state(state);
    read.merge(write)
}

// ---------------------------------------------------------------------------
// Extraction d'identité optionnelle (list/détail publics)
// ---------------------------------------------------------------------------

/// Utilisateur éventuel : Bearer absent → anonyme (`None`) ; Bearer présent
/// mais invalide → 401 shape FastAPI HTTPBearer (miroir [`HubUser`] — un
/// token fourni et invalide ne déclasse JAMAIS en anonyme).
#[derive(Debug, Default)]
pub struct OptionalUser(pub Option<TokenPayload>);

impl<S> FromRequestParts<S> for OptionalUser
where
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        let Some(token) = parts
            .headers
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(bearer_of)
        else {
            return Ok(OptionalUser(None));
        };
        let auth = parts.extensions.get::<Arc<HubAuth>>().ok_or_else(|| {
            unauthorized_500(
                "HubAuth absent des extensions — montez Extension(Arc<HubAuth>) sur le routeur",
            )
        })?;
        let payload = auth.validate(&token).await.map_err(auth_rejection_for)?;
        Ok(OptionalUser(Some(payload)))
    }
}

/// `Bearer <token>` → token (miroir auth::bearer_token).
fn bearer_of(value: &str) -> Option<String> {
    let token = value
        .strip_prefix("Bearer ")
        .or_else(|| value.strip_prefix("bearer "))?
        .trim();
    if token.is_empty() {
        None
    } else {
        Some(token.to_string())
    }
}

/// Shapes d'erreur — miroir exact `auth::auth_rejection(_for)`.
fn auth_rejection_for(err: AuthError) -> Response {
    match err {
        AuthError::Expired | AuthError::Invalid(_) | AuthError::UnknownKey(_) => {
            rejection(StatusCode::UNAUTHORIZED, "Not authenticated")
        }
        AuthError::Unavailable | AuthError::PemUnavailable => {
            rejection(StatusCode::SERVICE_UNAVAILABLE, &err.to_string())
        }
        AuthError::Internal(_) | AuthError::Configuration(_) => {
            error!("❌ {err}");
            rejection(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string())
        }
    }
}

fn rejection(status: StatusCode, detail: &str) -> Response {
    let mut response = (status, Json(json!({ "detail": detail }))).into_response();
    if status == StatusCode::UNAUTHORIZED {
        response
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    }
    response
}

fn unauthorized_500(detail: &str) -> Response {
    rejection(StatusCode::INTERNAL_SERVER_ERROR, detail)
}

fn detail_response(status: StatusCode, detail: String) -> Response {
    (status, Json(json!({ "detail": detail }))).into_response()
}

const ITEM_NOT_FOUND: &str = "Item introuvable";
const NOT_OWNER: &str = "Action réservée au propriétaire";

// ---------------------------------------------------------------------------
// Représentation — table `items` (miroir hub_socle.models_core.Item)
// ---------------------------------------------------------------------------

#[derive(Debug, sqlx::FromRow)]
struct Item {
    id: i64,
    title: String,
    description: Option<String>,
    is_public: bool,
    owner: String,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

/// Shape de réponse (parité ItemResponse canari : champs plats).
fn item_json(item: &Item) -> Value {
    json!({
        "id": item.id,
        "title": item.title,
        "description": item.description,
        "is_public": item.is_public,
        "owner": item.owner,
        "created_at": item.created_at.to_rfc3339(),
        "updated_at": item.updated_at.to_rfc3339(),
    })
}

const ITEM_COLUMNS: &str = "id, title, description, is_public, owner, created_at, updated_at";

fn is_admin(state: &AppState, user: &TokenPayload) -> bool {
    user.get_app_role_level(&state.cfg.app_slug) >= RoleLevel::ADMIN.level()
}

/// Owner|admin — PUT/DELETE (miroir `_get_owned_item` canari : 404 absent,
/// 403 autrui).
async fn fetch_owned_or_admin(
    state: &AppState,
    id: i64,
    user: &TokenPayload,
) -> Result<Item, Response> {
    let item = fetch_visible(state, id, Some(user)).await?;
    if item.owner != user.sub && !is_admin(state, user) {
        return Err(rejection(StatusCode::FORBIDDEN, NOT_OWNER));
    }
    Ok(item)
}

/// Fetch avec visibilité : admin = tout, authentifié = publics + siens,
/// anon = publics. Item privé d'autrui → 404 (aucune fuite d'existence).
async fn fetch_visible(
    state: &AppState,
    id: i64,
    user: Option<&TokenPayload>,
) -> Result<Item, Response> {
    let selection = match user {
        Some(user) if is_admin(state, user) => {
            sqlx::query_as::<_, Item>(&format!("SELECT {ITEM_COLUMNS} FROM items WHERE id = $1"))
                .bind(id)
                .fetch_optional(&state.pool)
                .await
        }
        Some(user) => {
            sqlx::query_as::<_, Item>(&format!(
                "SELECT {ITEM_COLUMNS} FROM items \
                 WHERE id = $1 AND (is_public = TRUE OR owner = $2)"
            ))
            .bind(id)
            .bind(&user.sub)
            .fetch_optional(&state.pool)
            .await
        }
        None => {
            sqlx::query_as::<_, Item>(&format!(
                "SELECT {ITEM_COLUMNS} FROM items WHERE id = $1 AND is_public = TRUE"
            ))
            .bind(id)
            .fetch_optional(&state.pool)
            .await
        }
    };
    selection
        .map_err(|err| {
            error!("❌ Lecture item {id}: {err}");
            detail_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Lecture de l'item impossible : {err}"),
            )
        })?
        .ok_or_else(|| rejection(StatusCode::NOT_FOUND, ITEM_NOT_FOUND))
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

// Fix round 1 (I-2) — validation Query shape FastAPI/pydantic v2, jamais de
// clamp silencieux. Ground truth : FastAPI + pydantic 2.x sur les
// déclarations socle `Query(1, ge=1)` / `Query(20, ge=1, le=100)` — input =
// chaîne BRUTE de la query, ctx présent pour les contraintes, loc
// ["query", <champ>], erreurs cumulées (ordre pydantic : page puis per_page).

/// Erreurs de validation Query cumulées → 422 `{"detail": [...]}`.
fn query_validation_error(errors: Vec<Value>) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({ "detail": errors })),
    )
        .into_response()
}

/// Parse un paramètre Query entier : erreur int_parsing (shape pydantic) si
/// non parsable, sinon contraintes ge/le. `None` si absent ou en erreur
/// (l'erreur est poussée dans `errors`).
fn validate_query_int(
    raw: Option<&String>,
    name: &str,
    bounds: Option<(i64, i64)>,
    errors: &mut Vec<Value>,
) -> Option<i64> {
    let Some(raw) = raw else {
        return None;
    };
    let parsed = match raw.trim().parse::<i64>() {
        Ok(value) => value,
        Err(_) => {
            errors.push(json!({
                "type": "int_parsing",
                "loc": ["query", name],
                "msg": "Input should be a valid integer, unable to parse string as an integer",
                "input": raw,
            }));
            return None;
        }
    };
    if let Some((ge, le)) = bounds {
        if parsed < ge {
            errors.push(json!({
                "type": "greater_than_equal",
                "loc": ["query", name],
                "msg": format!("Input should be greater than or equal to {ge}"),
                "input": raw,
                "ctx": { "ge": ge },
            }));
            return None;
        }
        if parsed > le {
            errors.push(json!({
                "type": "less_than_equal",
                "loc": ["query", name],
                "msg": format!("Input should be less than or equal to {le}"),
                "input": raw,
                "ctx": { "le": le },
            }));
            return None;
        }
    }
    Some(parsed)
}

async fn list_items(
    State(state): State<Arc<AppState>>,
    Query(params): Query<std::collections::HashMap<String, String>>,
    user: OptionalUser,
) -> Response {
    // Parité Query(1, ge=1) / Query(20, ge=1, le=100) : tout écart → 422.
    let mut errors: Vec<Value> = Vec::new();
    let page = validate_query_int(params.get("page"), "page", Some((1, i64::MAX)), &mut errors)
        .unwrap_or(1);
    let per_page = validate_query_int(
        params.get("per_page"),
        "per_page",
        Some((1, 100)),
        &mut errors,
    )
    .unwrap_or(20);
    if !errors.is_empty() {
        return query_validation_error(errors);
    }
    match list_page(&state, user.0.as_ref(), page, per_page).await {
        Ok(body) => body.into_response(),
        Err(response) => response,
    }
}

fn list_db_error(err: sqlx::Error) -> Response {
    error!("❌ Liste items: {err}");
    detail_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("Liste des items impossible : {err}"),
    )
}

/// Une page de liste : total (COUNT après filtre visibilité, AVANT
/// pagination — miroir count_query sur subquery, routes/items.py:57-58) +
/// items + shape PaginatedResponse (ruling fix round 1, I-3).
async fn list_page(
    state: &AppState,
    user: Option<&TokenPayload>,
    page: i64,
    per_page: i64,
) -> Result<Json<Value>, Response> {
    let offset = (page - 1).saturating_mul(per_page);
    let (total, items) = match user {
        Some(user) if is_admin(state, user) => {
            let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM items")
                .fetch_one(&state.pool)
                .await
                .map_err(list_db_error)?;
            let items = sqlx::query_as::<_, Item>(&format!(
                "SELECT {ITEM_COLUMNS} FROM items \
                 ORDER BY created_at DESC, id DESC LIMIT $1 OFFSET $2"
            ))
            .bind(per_page)
            .bind(offset)
            .fetch_all(&state.pool)
            .await
            .map_err(list_db_error)?;
            (total, items)
        }
        Some(user) => {
            let total: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM items WHERE is_public = TRUE OR owner = $1",
            )
            .bind(&user.sub)
            .fetch_one(&state.pool)
            .await
            .map_err(list_db_error)?;
            let items = sqlx::query_as::<_, Item>(&format!(
                "SELECT {ITEM_COLUMNS} FROM items \
                 WHERE is_public = TRUE OR owner = $1 \
                 ORDER BY created_at DESC, id DESC LIMIT $2 OFFSET $3"
            ))
            .bind(&user.sub)
            .bind(per_page)
            .bind(offset)
            .fetch_all(&state.pool)
            .await
            .map_err(list_db_error)?;
            (total, items)
        }
        None => {
            let total: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM items WHERE is_public = TRUE")
                    .fetch_one(&state.pool)
                    .await
                    .map_err(list_db_error)?;
            let items = sqlx::query_as::<_, Item>(&format!(
                "SELECT {ITEM_COLUMNS} FROM items WHERE is_public = TRUE \
                 ORDER BY created_at DESC, id DESC LIMIT $1 OFFSET $2"
            ))
            .bind(per_page)
            .bind(offset)
            .fetch_all(&state.pool)
            .await
            .map_err(list_db_error)?;
            (total, items)
        }
    };
    // Shape PaginatedResponse (schemas_core.py:96-102) — parité exacte :
    // pages = (total + per_page - 1) // per_page (total 0 → 0).
    let pages = (total + per_page - 1) / per_page;
    Ok(Json(json!({
        "items": items.iter().map(item_json).collect::<Vec<_>>(),
        "total": total,
        "page": page,
        "per_page": per_page,
        "pages": pages,
    })))
}

#[derive(Debug, Deserialize)]
struct ItemCreate {
    title: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    is_public: bool,
}

/// Garde métier ITEMS_MAX_NAME_LENGTH (Config extra, défaut 120) → 422 avec
/// la limite dans le message (parité canari : « Nom trop long : N
/// caractères (maximum M) »).
fn validate_title(state: &AppState, title: &str) -> Result<(), Response> {
    let limit = state.cfg.items_max_name_length;
    let len = title.chars().count();
    if len > limit {
        return Err(detail_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("Nom trop long : {len} caractères (maximum {limit})"),
        ));
    }
    Ok(())
}

async fn create_item(
    State(state): State<Arc<AppState>>,
    guard: RoleGuard,
    Json(payload): Json<ItemCreate>,
) -> Response {
    if let Err(response) = validate_title(&state, &payload.title) {
        return response;
    }
    let owner = guard.payload().sub.clone();
    let created = sqlx::query_as::<_, Item>(&format!(
        "INSERT INTO items (title, description, is_public, owner) \
         VALUES ($1, $2, $3, $4) RETURNING {ITEM_COLUMNS}"
    ))
    .bind(&payload.title)
    .bind(&payload.description)
    .bind(payload.is_public)
    .bind(&owner)
    .fetch_one(&state.pool)
    .await;
    match created {
        Ok(item) => (StatusCode::CREATED, Json(item_json(&item))).into_response(),
        Err(err) => {
            error!("❌ Création item: {err}");
            detail_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Création de l'item impossible : {err}"),
            )
        }
    }
}

async fn get_item(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    user: OptionalUser,
) -> Response {
    let Ok(id) = id.parse::<i64>() else {
        return rejection(StatusCode::NOT_FOUND, ITEM_NOT_FOUND);
    };
    match fetch_visible(&state, id, user.0.as_ref()).await {
        Ok(item) => Json(item_json(&item)).into_response(),
        Err(response) => response,
    }
}

#[derive(Debug, Deserialize)]
struct ItemUpdate {
    title: String,
    /// Champ présent → remplace, absent ou null → conservé (démo : pas de
    /// distinction sémantique null/absent).
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    is_public: Option<bool>,
}

async fn update_item(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    guard: RoleGuard,
    Json(payload): Json<ItemUpdate>,
) -> Response {
    let Ok(id) = id.parse::<i64>() else {
        return rejection(StatusCode::NOT_FOUND, ITEM_NOT_FOUND);
    };
    if let Err(response) = fetch_owned_or_admin(&state, id, guard.payload()).await {
        return response;
    }
    if let Err(response) = validate_title(&state, &payload.title) {
        return response;
    }
    let description = payload.description;
    let updated = sqlx::query_as::<_, Item>(&format!(
        "UPDATE items SET title = $1, \
         description = COALESCE($2, description), \
         is_public = COALESCE($3, is_public), \
         updated_at = NOW() \
         WHERE id = $4 RETURNING {ITEM_COLUMNS}"
    ))
    .bind(&payload.title)
    .bind(description)
    .bind(payload.is_public)
    .bind(id)
    .fetch_one(&state.pool)
    .await;
    match updated {
        Ok(item) => Json(item_json(&item)).into_response(),
        Err(err) => {
            error!("❌ Mise à jour item {id}: {err}");
            detail_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Mise à jour de l'item impossible : {err}"),
            )
        }
    }
}

async fn delete_item(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    guard: RoleGuard,
) -> Response {
    let Ok(id) = id.parse::<i64>() else {
        return rejection(StatusCode::NOT_FOUND, ITEM_NOT_FOUND);
    };
    if let Err(response) = fetch_owned_or_admin(&state, id, guard.payload()).await {
        return response;
    }
    match sqlx::query("DELETE FROM items WHERE id = $1")
        .bind(id)
        .execute(&state.pool)
        .await
    {
        Ok(_) => Json(json!({ "message": "Item supprimé" })).into_response(),
        Err(err) => {
            error!("❌ Suppression item {id}: {err}");
            detail_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Suppression de l'item impossible : {err}"),
            )
        }
    }
}
