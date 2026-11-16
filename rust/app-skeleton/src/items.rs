// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

//! Routes CRUD `/api/items` démo — miroir canari (`routes/items.py`)
//! adapté au modèle démo du socle (`hub_socle.models_core.Item`, table
//! `items` : id, title, description, is_public, owner, timestamps) :
//!
//! - `GET /api/items` : pagination (`page >= 1`, `per_page` 1..=100,
//!   défaut 20 — hors bornes → 422 shape pydantic) ; visibilité — anon =
//!   publics, authentifié = publics + siens, admin = tout (extraction
//!   d'identité OPTIONNELLE : token absent OU INVALIDE → anonyme, parité
//!   stricte `get_optional_user` auth.py:799-812) ; réponse =
//!   `PaginatedResponse {items, total, page, per_page, pages}` (ruling
//!   fix round 1, I-3) ;
//! - `POST /api/items` : 201, gated `require_role(USER)` ; garde métier
//!   `ITEMS_MAX_NAME_LENGTH` (Config extra, défaut 120) → 422 avec la
//!   limite dans le message (parité canari) ;
//! - `GET /api/items/{id}` : item manquant → 404 « Item non trouvé » ;
//!   item PRIVÉ : anon → 401 « Authentification requise », authentifié
//!   non-owner non-admin → 403 « Accès non autorisé » (parité
//!   routes/items.py:111-121, fix round 1 M-2) ;
//! - `PUT` : owner ou admin ; mise à jour CHAMP PAR CHAMP selon présence
//!   (parité `model_dump(exclude_unset=True)` — null explicite → NULL,
//!   fix round 1 M-1) ;
//! - `DELETE` : 200 `{message, detail}` puis 404 au GET suivant.
//!
//! Messages d'erreur = EXACTEMENT ceux du socle démo (routes/items.py) :
//! la suite de contrat (T13+) compare les shapes.

use std::sync::Arc;

use axum::extract::{FromRequestParts, Path, Query, State};
use axum::http::header::AUTHORIZATION;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use tracing::{debug, error};

use hub_client::auth::{require_role, HubAuth, RoleGuard, RoleLevel, TokenPayload};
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

/// Utilisateur éventuel : Bearer absent OU INVALIDE → anonyme (`None`) —
/// parité stricte `get_optional_user` (auth.py:799-812 : toute exception de
/// décodage est avalée → None). Les routes à identité optionnelle gardent
/// leur comportement anonyme ; la route gère elle-même le 401/403
/// applicatif (fix round 1 M-2 : item privé → 401 anon / 403 autrui).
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
        let Some(auth) = parts.extensions.get::<Arc<HubAuth>>() else {
            return Err(detail_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "HubAuth absent des extensions — montez Extension(Arc<HubAuth>) sur le routeur"
                    .to_string(),
            ));
        };
        match auth.validate(&token).await {
            Ok(payload) => Ok(OptionalUser(Some(payload))),
            Err(err) => {
                // Parité get_optional_user : exception avalée → anonyme.
                debug!("🔑 Token invalide sur route optionnelle — traité anonyme : {err}");
                Ok(OptionalUser(None))
            }
        }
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

fn detail_response(status: StatusCode, detail: String) -> Response {
    (status, Json(json!({ "detail": detail }))).into_response()
}

/// Parse un id de path — parité FastAPI `item_id: int` (routes/items.py) :
/// non numérique → 422 shape pydantic v2 (`int_parsing`, loc
/// `["path","item_id"]`), JAMAIS un 404 (T13, divergence GET {id} arbitré
/// : le 404 masquait une erreur de requête client).
fn path_item_id(raw: &str) -> Result<i64, Response> {
    raw.parse::<i64>().map_err(|_| {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({
                "detail": [json!({
                    "type": "int_parsing",
                    "loc": ["path", "item_id"],
                    "msg": "Input should be a valid integer, unable to parse string as an integer",
                    "input": raw,
                })],
            })),
        )
            .into_response()
    })
}

// Messages EXACTS du socle démo (routes/items.py) — la suite de contrat
// (T13+) compare les shapes.
const ITEM_NOT_FOUND: &str = "Item non trouvé";
const AUTH_REQUIRED: &str = "Authentification requise";
const GET_FORBIDDEN: &str = "Accès non autorisé";
const PUT_FORBIDDEN: &str = "Seul le propriétaire peut modifier";
const DELETE_FORBIDDEN: &str = "Seul le propriétaire peut supprimer";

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

/// Owner|admin — PUT/DELETE (parité routes/items.py:135-144 : 404 absent
/// d'abord, 403 autrui ensuite, message PAR ENDPOINT). `forbidden` =
/// message socle exact (« Seul le propriétaire peut modifier/supprimer »).
async fn fetch_owned_or_admin(
    state: &AppState,
    id: i64,
    user: &TokenPayload,
    forbidden: &str,
) -> Result<Item, Response> {
    let item = fetch_by_id(state, id).await?;
    if item.owner != user.sub && !is_admin(state, user) {
        return Err(detail_response(
            StatusCode::FORBIDDEN,
            forbidden.to_string(),
        ));
    }
    Ok(item)
}

/// Fetch SANS filtre de visibilité (parité routes/items.py:108-112 :
/// l'item manquant → 404 ; la visibilité est vérifiée ENSUITE par le
/// handler — 401 anon / 403 autrui sur item privé, fix round 1 M-2).
async fn fetch_by_id(state: &AppState, id: i64) -> Result<Item, Response> {
    sqlx::query_as::<_, Item>(&format!("SELECT {ITEM_COLUMNS} FROM items WHERE id = $1"))
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .map_err(|err| {
            error!("❌ Lecture item {id}: {err}");
            detail_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Lecture de l'item impossible : {err}"),
            )
        })?
        .ok_or_else(|| detail_response(StatusCode::NOT_FOUND, ITEM_NOT_FOUND.to_string()))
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

/// Validation du titre fourni — ORDRE Python (FastAPI) :
/// 1. contraintes pydantic `ItemBase.title` (min_length=1, max_length=255)
///    → 422 array shape pydantic v2 (`string_too_short` / `string_too_long`,
///    loc ["body","title"]) ;
/// 2. garde métier ITEMS_MAX_NAME_LENGTH (Config extra, défaut 120)
///    → 422 « Nom trop long : N caractères (maximum M) » (canari).
/// Fix ledger G7 « title min/max 255 non répliqué ».
fn validate_title(state: &AppState, title: &str) -> Result<(), Response> {
    let len = title.chars().count();
    if len < 1 {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({
                "detail": [json!({
                    "type": "string_too_short",
                    "loc": ["body", "title"],
                    "msg": "String should have at least 1 character",
                    "input": title,
                    "ctx": {"min_length": 1},
                })],
            })),
        )
            .into_response());
    }
    if len > 255 {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({
                "detail": [json!({
                    "type": "string_too_long",
                    "loc": ["body", "title"],
                    "msg": "String should have at most 255 characters",
                    "input": title,
                    "ctx": {"max_length": 255},
                })],
            })),
        )
            .into_response());
    }
    let limit = state.cfg.items_max_name_length;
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
    let id = match path_item_id(&id) {
        Ok(id) => id,
        Err(response) => return response,
    };
    // Parité routes/items.py:108-121 (fix round 1 M-2) : l'item est
    // d'abord récupéré SANS filtre (manquant → 404), puis la visibilité
    // est vérifiée : privé + anon → 401, privé + autrui → 403.
    let item = match fetch_by_id(&state, id).await {
        Ok(item) => item,
        Err(response) => return response,
    };
    if !item.is_public {
        match user.0.as_ref() {
            None => return detail_response(StatusCode::UNAUTHORIZED, AUTH_REQUIRED.to_string()),
            Some(current) if item.owner != current.sub && !is_admin(&state, current) => {
                return detail_response(StatusCode::FORBIDDEN, GET_FORBIDDEN.to_string());
            }
            _ => {}
        }
    }
    Json(item_json(&item)).into_response()
}

#[derive(Debug, Deserialize)]
struct ItemUpdate {
    /// Parité ItemUpdate socle + `model_dump(exclude_unset=True)` (fix
    /// round 1 M-1) : champ ABSENT → conservé, null EXPLICITE → NULL,
    /// valeur → remplace.
    #[serde(default, deserialize_with = "double_option")]
    title: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    description: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    is_public: Option<Option<bool>>,
}

/// `Option<Option<T>>` sans ambiguity : absent → None (conserver — via
/// `#[serde(default)]`), null → Some(None) (mettre à NULL, parité
/// exclude_unset), valeur → Some(Some(v)).
fn double_option<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    match value {
        Value::Null => Ok(Some(None)),
        value => serde_json::from_value(value)
            .map(Some)
            .map_err(serde::de::Error::custom),
    }
}

async fn update_item(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    guard: RoleGuard,
    Json(payload): Json<ItemUpdate>,
) -> Response {
    let id = match path_item_id(&id) {
        Ok(id) => id,
        Err(response) => return response,
    };
    let ItemUpdate {
        title,
        description,
        is_public,
    } = payload;
    // Contraintes pydantic du titre fourni : Python les applique à la
    // résolution du body, AVANT le handler (fetch/ownership) — un PUT sur
    // un item inexistant avec un titre invalide répond 422, pas 404.
    if let Some(Some(ref new_title)) = title {
        if let Err(response) = validate_title(&state, new_title) {
            return response;
        }
    }
    let item = match fetch_owned_or_admin(&state, id, guard.payload(), PUT_FORBIDDEN).await {
        Ok(item) => item,
        Err(response) => return response,
    };

    // Mise à jour CHAMP PAR CHAMP selon présence (parité exclude_unset :
    // null fourni → NULL, absent → conservé — fix round 1 M-1).
    if title.is_none() && description.is_none() && is_public.is_none() {
        // Parité socle : aucun champ fourni → item inchangé (pas de bump
        // updated_at).
        return Json(item_json(&item)).into_response();
    }
    // Parité SQLAlchemy (setattr sans changement → pas d'UPDATE → pas de
    // bump updated_at, ledger G7 « PUT no-op ») : une écriture n'a lieu
    // que si AU MOINS UN champ fourni diffère de la valeur courante.
    let title_differs = match &title {
        Some(Some(value)) => *value != item.title,
        // null explicite sur NOT NULL → UPDATE → 500 (parité
        // IntegrityError Python, quirk pinné fix round 1 M-1).
        Some(None) => true,
        None => false,
    };
    let description_differs = match &description {
        Some(Some(value)) => Some(value.clone()) != item.description,
        // null fourni : ne change que si la colonne n'est pas déjà NULL.
        Some(None) => item.description.is_some(),
        None => false,
    };
    let is_public_differs = match &is_public {
        Some(Some(value)) => *value != item.is_public,
        Some(None) => true, // null sur NOT NULL → UPDATE → 500 (parité)
        None => false,
    };
    if !title_differs && !description_differs && !is_public_differs {
        // Aucun changement effectif (PUT vide, valeurs identiques, null
        // sur NULL déjà en base) → item rendu tel quel, updated_at intact.
        return Json(item_json(&item)).into_response();
    }
    let mut builder = sqlx::QueryBuilder::new("UPDATE items SET updated_at = NOW()");
    match title {
        None => {}
        Some(None) => {
            builder.push(", title = NULL");
        }
        Some(Some(ref title)) => {
            // Contraintes déjà validées en tête de handler (pydantic +
            // garde) — bind direct.
            builder.push(", title = ");
            builder.push_bind(title.clone());
        }
    }
    match description {
        None => {}
        Some(None) => {
            builder.push(", description = NULL");
        }
        Some(Some(ref description)) => {
            builder.push(", description = ");
            builder.push_bind(description.clone());
        }
    }
    match is_public {
        None => {}
        Some(None) => {
            builder.push(", is_public = NULL");
        }
        Some(Some(is_public)) => {
            builder.push(", is_public = ");
            builder.push_bind(is_public);
        }
    }
    builder.push(" WHERE id = ");
    builder.push_bind(id);
    builder.push(format!(" RETURNING {ITEM_COLUMNS}"));
    let updated = builder
        .build_query_as::<Item>()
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
    let id = match path_item_id(&id) {
        Ok(id) => id,
        Err(response) => return response,
    };
    if let Err(response) = fetch_owned_or_admin(&state, id, guard.payload(), DELETE_FORBIDDEN).await
    {
        return response;
    }
    match sqlx::query("DELETE FROM items WHERE id = $1")
        .bind(id)
        .execute(&state.pool)
        .await
    {
        // Shape MessageResponse socle (routes/items.py:188) : message +
        // détail id (fix round 1 — la suite de contrat compare les shapes).
        Ok(_) => Json(json!({
            "message": "Item supprimé",
            "detail": format!("Item #{id} supprimé avec succès"),
        }))
        .into_response(),
        Err(err) => {
            error!("❌ Suppression item {id}: {err}");
            detail_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Suppression de l'item impossible : {err}"),
            )
        }
    }
}
