// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

//! Routes CRUD `/api/items` — DIALECTE DE L'APP GÉNÉRÉE, miroir byte-exact
//! du template INITIALISE v2 (`BACKEND_ROUTES_ITEMS` / `BACKEND_MIGRATION` /
//! `schemas.py` / App.jsx). Ce n'est PAS le modèle démo du socle
//! (`hub_socle.models_core.Item`) — fix « dialecte items » :
//!
//! - table `app_items` : id VARCHAR(36) uuid4, name VARCHAR(255), owner,
//!   created_at (PAS de description/is_public/updated_at) ;
//! - `require_role(USER)` sur les 4 handlers (route_layer) : 401 sans
//!   token = « Token d'authentification requis » (message auth hub-client
//!   réaligné G7) ; 403 rôle insuffisant = « Rôle insuffisant. Requis:
//!   user, Actuel: <rôle> » ;
//! - `POST` 201 `{id, name, owner, created_at}` ; garde métier
//!   `ITEMS_MAX_NAME_LENGTH` (Config extra, défaut 120) → 422 string
//!   byte-exact « Nom trop long : {n} caractères (maximum {max}) » ;
//!   `name` vide → 422 shape pydantic string_too_short (Field
//!   min_length=1) ;
//! - `GET` = **TABLEAU NU** de ItemResponse, `WHERE owner = user.sub
//!   ORDER BY created_at DESC` (cloisonnement total — PAS de visibilité
//!   is_public, PAS de pagination) ;
//! - `GET /{id}` : absent → 404 « Item introuvable » ; autrui → 403
//!   « Action réservée au propriétaire » (helper unique
//!   `fetch_owned_item`, miroir `_get_owned_item`) ;
//! - `DELETE` → 200 `{message: "Item supprimé"}` puis 404 au GET suivant ;
//! - **PAS de PUT** ;
//! - commit explicite : chaque écriture est un statement sqlx unique
//!   auto-commité AVANT la réponse — visible immédiatement par une session
//!   indépendante (test 2-sessions, miroir « commit en dernière
//!   instruction du handler » du template Python).
//!
//! Le frontend généré (App.jsx) consomme exactement ce contrat :
//! `items.map` sur le tableau brut, `POST {name}`, `DELETE {id}`.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Json, Router};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use tracing::error;

use hub_client::auth::{require_role, RoleGuard, RoleLevel, TokenPayload};
use hub_client::state::AppState;

// ---------------------------------------------------------------------------
// Routeur — 4 handlers, tous gated require_role(USER) (dialecte canari)
// ---------------------------------------------------------------------------

/// Routeur items — à passer en `extra` à
/// [`hub_client::app::create_router`] (items démo d'abord, extras métier EN
/// DERNIER).
pub fn items_router(state: Arc<AppState>) -> Router {
    // route_layer appliqué aux DEUX chemins : require_role(USER) sur les
    // 4 handlers (le gate répond AVANT tout accès SQL/body).
    Router::new()
        .route("/api/items", get(list_items).post(create_item))
        .route("/api/items/{id}", get(get_item).delete(delete_item))
        .route_layer(Extension(require_role(RoleLevel::USER)))
        .with_state(state)
}

// ---------------------------------------------------------------------------
// Représentation — table `app_items` (miroir models.py du template)
// ---------------------------------------------------------------------------

#[derive(Debug, sqlx::FromRow)]
struct Item {
    id: String,
    name: String,
    owner: String,
    created_at: DateTime<Utc>,
}

/// Shape ItemResponse EXACTE (schemas.py) : 4 champs plats.
fn item_json(item: &Item) -> Value {
    json!({
        "id": item.id,
        "name": item.name,
        "owner": item.owner,
        "created_at": item.created_at.to_rfc3339(),
    })
}

const ITEM_COLUMNS: &str = "id, name, owner, created_at";

fn db_error(context: &str, err: sqlx::Error) -> Response {
    error!("❌ {context}: {err}");
    detail_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("Opération impossible : {err}"),
    )
}

fn detail_response(status: StatusCode, detail: String) -> Response {
    (status, Json(json!({ "detail": detail }))).into_response()
}

/// Item du demandeur UNIQUEMENT — 404 propre si absent, 403 si autrui
/// (miroir byte-exact `_get_owned_item`, BACKEND_ROUTES_ITEMS).
// Erreur = `Response` complète (128 octets) : l'idiome axum — le handler la
// rend telle quelle. Un Box n'économiserait qu'un déplacement par appel,
// devant un aller-retour base de données.
#[allow(clippy::result_large_err)]
async fn fetch_owned_item(
    state: &AppState,
    item_id: &str,
    user: &TokenPayload,
) -> Result<Item, Response> {
    let item = sqlx::query_as::<_, Item>(&format!(
        "SELECT {ITEM_COLUMNS} FROM app_items WHERE id = $1"
    ))
    .bind(item_id)
    .fetch_optional(&state.pool)
    .await
    .map_err(|err| db_error("Lecture item", err))?;
    let Some(item) = item else {
        return Err(detail_response(
            StatusCode::NOT_FOUND,
            "Item introuvable".to_string(),
        ));
    };
    if item.owner != user.sub {
        return Err(detail_response(
            StatusCode::FORBIDDEN,
            "Action réservée au propriétaire".to_string(),
        ));
    }
    Ok(item)
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct ItemCreate {
    name: String,
}

/// Garde métier ITEMS_MAX_NAME_LENGTH (Config extra, défaut 120) → 422
/// string byte-exact (f-string du template : « Nom trop long : {n}
/// caractères (maximum {max}) »).
// Même convention d'erreur que fetch_owned_item : `Response` complète,
// rendue telle quelle par le handler (un déplacement par création).
#[allow(clippy::result_large_err)]
fn validate_name(state: &AppState, name: &str) -> Result<(), Response> {
    let limit = state.cfg.items_max_name_length;
    let len = name.chars().count();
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
    // Field(name, min_length=1) du template (pydantic) → 422 shape v2.
    if payload.name.is_empty() {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": [{
                "type": "string_too_short",
                "loc": ["body", "name"],
                "msg": "String should have at least 1 character",
                "input": "",
                "ctx": {"min_length": 1},
            }]})),
        )
            .into_response();
    }
    if let Err(response) = validate_name(&state, &payload.name) {
        return response;
    }
    let owner = guard.payload().sub.clone();
    // id VARCHAR(36) uuid4 (miroir str(uuid.uuid4()) Python).
    let item_id = uuid::Uuid::new_v4().to_string();
    // Statement unique auto-commité AVANT la réponse : visible immédiatement
    // par une session indépendante (test 2-sessions).
    let created = sqlx::query_as::<_, Item>(&format!(
        "INSERT INTO app_items (id, name, owner) VALUES ($1, $2, $3) \
         RETURNING {ITEM_COLUMNS}"
    ))
    .bind(&item_id)
    .bind(&payload.name)
    .bind(&owner)
    .fetch_one(&state.pool)
    .await;
    match created {
        Ok(item) => (StatusCode::CREATED, Json(item_json(&item))).into_response(),
        Err(err) => db_error("Création item", err),
    }
}

async fn list_items(State(state): State<Arc<AppState>>, guard: RoleGuard) -> Response {
    // Cloisonnement owner TOTAL (pas de visibilité is_public — dialecte
    // app générée) + TABLEAU NU (pas de pagination), ORDER created_at DESC.
    let items = sqlx::query_as::<_, Item>(&format!(
        "SELECT {ITEM_COLUMNS} FROM app_items WHERE owner = $1 \
         ORDER BY created_at DESC"
    ))
    .bind(&guard.payload().sub)
    .fetch_all(&state.pool)
    .await;
    match items {
        Ok(items) => Json(Value::Array(items.iter().map(item_json).collect())).into_response(),
        Err(err) => db_error("Liste items", err),
    }
}

async fn get_item(
    State(state): State<Arc<AppState>>,
    Path(item_id): Path<String>,
    guard: RoleGuard,
) -> Response {
    match fetch_owned_item(&state, &item_id, guard.payload()).await {
        Ok(item) => Json(item_json(&item)).into_response(),
        Err(response) => response,
    }
}

async fn delete_item(
    State(state): State<Arc<AppState>>,
    Path(item_id): Path<String>,
    guard: RoleGuard,
) -> Response {
    let item = match fetch_owned_item(&state, &item_id, guard.payload()).await {
        Ok(item) => item,
        Err(response) => return response,
    };
    let deleted = sqlx::query("DELETE FROM app_items WHERE id = $1")
        .bind(&item.id)
        .execute(&state.pool)
        .await;
    match deleted {
        // MessageResponse canari : message SEUL (pas de champ detail).
        Ok(_) => Json(json!({ "message": "Item supprimé" })).into_response(),
        Err(err) => db_error("Suppression item", err),
    }
}
