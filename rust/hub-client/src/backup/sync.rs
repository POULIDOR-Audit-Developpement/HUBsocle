// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

//! Synchronisation des backups avec le Hub — parité `sync_to_hub` /
//! `sync_from_hub` (routes/backup.py:1203-1384) :
//! - sync-to-hub : crée un backup puis l'envoie au Hub en MULTIPART
//!   `POST /api/apps/{APP_SLUG}/backup` (champs form `backup_id`,
//!   `app_version`, `format_version`, `total_tables`, `total_rows`,
//!   `total_files`, `checksum`, `description` ; timeout 120) via
//!   [`crate::m2m::M2M::call_hub_endpoint_multipart`] ;
//! - sync-from-hub : `GET /api/apps/{slug}/backup/latest` puis
//!   `POST /api/apps/{slug}/backup/{id}/restore` json `{"clear_existing":…}`
//!   (timeout 300), mapping de réponse avec champs compat.

use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Map, Value};
use tracing::{error, info};

use crate::auth::RoleGuard;
use crate::state::AppState;

use super::RestoreError;

/// Timeout de l'envoi multipart au Hub — parité `timeout=120.0`.
const SYNC_TO_HUB_TIMEOUT: Duration = Duration::from_secs(120);
/// Timeout par défaut d'un appel Hub — parité httpx default 30 s.
const DEFAULT_HUB_TIMEOUT: Duration = Duration::from_secs(30);
/// Timeout de la restauration déclenchée chez le Hub — parité `timeout=300.0`.
const SYNC_FROM_HUB_TIMEOUT: Duration = Duration::from_secs(300);

fn not_registered() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({
            "detail": "Application non enregistrée auprès du Hub. Vérifiez la connexion."
        })),
    )
        .into_response()
}

fn hub_error(status: StatusCode, detail: impl std::fmt::Display) -> Response {
    (status, Json(json!({ "detail": detail.to_string() }))).into_response()
}

/// Extrait un corps JSON OPTIONNEL (FastAPI `request: Model = None`) :
/// corps vide → défauts ; JSON invalide → None (400 géré par l'appelant).
async fn optional_json_body(body: &[u8]) -> Result<Option<Value>, RestoreError> {
    if body.is_empty() {
        return Ok(None);
    }
    match serde_json::from_slice::<Value>(body) {
        Ok(value) => Ok(Some(value)),
        Err(err) => Err(RestoreError::BadRequest(format!(
            "Corps JSON invalide: {err}"
        ))),
    }
}

// ---------------------------------------------------------------------------
// sync-to-hub
// ---------------------------------------------------------------------------

/// Pousse le backup complet vers le Hub central : crée le backup puis
/// l'envoie en multipart avec auth M2M.
pub async fn sync_to_hub(
    State(state): State<std::sync::Arc<AppState>>,
    guard: RoleGuard,
    body: axum::body::Bytes,
) -> Response {
    if !state
        .is_registered
        .load(std::sync::atomic::Ordering::Relaxed)
    {
        return not_registered();
    }
    info!(
        "☁️ Synchronisation générique vers le Hub initiée par {}",
        guard.payload().sub
    );

    let request = match optional_json_body(&body).await {
        Ok(request) => request,
        Err(err) => return hub_error(StatusCode::BAD_REQUEST, err.to_string()),
    };
    let description = request
        .as_ref()
        .and_then(|r| r.get("description"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    // 1. Créer un backup générique (interne partagé avec POST /backup).
    let backup_response = match super::export::create_backup(&state, &guard.payload().sub).await {
        Ok(response) => response,
        Err(err) => {
            error!("❌ Erreur création backup (sync): {err}");
            return hub_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Échec de la création du backup",
            );
        }
    };
    let metadata = backup_response
        .get("metadata")
        .cloned()
        .unwrap_or(Value::Object(Map::new()));
    let Some(backup_id) = metadata
        .get("backup_id")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return hub_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Échec de la création du backup",
        );
    };

    // 2. Lire le fichier backup (storage/_system/backups/backup_<id>.zip).
    let Some(zip_path) = super::backup_zip_path(&state.cfg, &backup_id) else {
        return hub_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Backup créé mais fichier introuvable",
        );
    };
    let Ok(backup_content) = std::fs::read(&zip_path) else {
        return hub_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Backup créé mais fichier introuvable",
        );
    };

    // 3. Envoyer au Hub via M2M en multipart/form-data.
    let endpoint = format!("/api/apps/{}/backup", state.cfg.app_slug);
    let result = state
        .m2m
        .call_hub_endpoint_multipart(
            &endpoint,
            "POST",
            SYNC_TO_HUB_TIMEOUT,
            None,
            &crate::m2m::MultipartUpload {
                file_field: "file".to_string(),
                file_name: format!("backup_{backup_id}.zip"),
                file_content_type: "application/zip".to_string(),
                file_bytes: backup_content,
                fields: vec![
                    ("backup_id".to_string(), backup_id.clone()),
                    (
                        "app_version".to_string(),
                        metadata
                            .get("app_version")
                            .and_then(Value::as_str)
                            .unwrap_or(&state.cfg.app_version())
                            .to_string(),
                    ),
                    (
                        "format_version".to_string(),
                        metadata
                            .get("format_version")
                            .and_then(Value::as_str)
                            .unwrap_or(super::FORMAT_VERSION)
                            .to_string(),
                    ),
                    (
                        "total_tables".to_string(),
                        metadata
                            .get("total_tables")
                            .map(|v| v.to_string())
                            .unwrap_or_else(|| "0".to_string()),
                    ),
                    (
                        "total_rows".to_string(),
                        metadata
                            .get("total_rows")
                            .map(|v| v.to_string())
                            .unwrap_or_else(|| "0".to_string()),
                    ),
                    (
                        "total_files".to_string(),
                        metadata
                            .get("total_files")
                            .map(|v| v.to_string())
                            .unwrap_or_else(|| "0".to_string()),
                    ),
                    (
                        "checksum".to_string(),
                        metadata
                            .get("checksum")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                    ),
                    ("description".to_string(), description),
                ],
            },
        )
        .await;

    let success = matches!(
        result.as_ref(),
        Some(value)
            if value.get("error").is_none()
                && value.get("success").and_then(Value::as_bool).unwrap_or(true)
    );
    if success {
        let hub_total_tables = metadata
            .get("total_tables")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let hub_total_rows = metadata
            .get("total_rows")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let hub_size_human = metadata
            .get("total_size_human")
            .and_then(Value::as_str)
            .unwrap_or("?");
        info!(
            "✅ Backup générique {backup_id} synchronisé avec le Hub \
             ({hub_total_tables} tables, {hub_total_rows} enregistrements)"
        );
        let detail = format!(
            "Backup ID: {backup_id}, Tables: {hub_total_tables}, \
             Enregistrements: {hub_total_rows}, Taille: {hub_size_human}",
        );
        let mut response = Map::new();
        response.insert("success".to_string(), Value::Bool(true));
        response.insert(
            "message".to_string(),
            Value::String("Backup synchronisé avec le Hub".to_string()),
        );
        response.insert("detail".to_string(), Value::String(detail));
        response.insert("backup_id".to_string(), Value::String(backup_id));
        response.insert("metadata".to_string(), metadata);
        Json(Value::Object(response)).into_response()
    } else {
        let error_msg = match result.as_ref() {
            Some(value) => value
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("Erreur inconnue")
                .to_string(),
            None => "Pas de réponse du Hub".to_string(),
        };
        hub_error(StatusCode::BAD_GATEWAY, format!("Erreur Hub: {error_msg}"))
    }
}

// ---------------------------------------------------------------------------
// sync-from-hub
// ---------------------------------------------------------------------------

/// Demande au Hub de restaurer le dernier backup vers cette application :
/// GET latest (si pas d'id) puis POST restore `{"clear_existing":…}` —
/// le Hub appelle POST /api/admin/restore sur cette application.
pub async fn sync_from_hub(
    State(state): State<std::sync::Arc<AppState>>,
    guard: RoleGuard,
    body: axum::body::Bytes,
) -> Response {
    if !state
        .is_registered
        .load(std::sync::atomic::Ordering::Relaxed)
    {
        return not_registered();
    }
    let request = match optional_json_body(&body).await {
        Ok(request) => request,
        Err(err) => return hub_error(StatusCode::BAD_REQUEST, err.to_string()),
    };
    let mut backup_id = request
        .as_ref()
        .and_then(|r| r.get("backup_id"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let clear_existing = request
        .as_ref()
        .and_then(|r| r.get("clear_existing"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    info!(
        "☁️ Demande de restauration générique depuis le Hub par {} (backup_id={})",
        guard.payload().sub,
        backup_id.as_deref().unwrap_or("aucun"),
    );

    let app_slug = &state.cfg.app_slug;

    // 1. Si pas de backup_id, récupérer les infos du dernier backup.
    if backup_id.is_none() {
        let latest_endpoint = format!("/api/apps/{app_slug}/backup/latest");
        let latest_result = state
            .m2m
            .call_hub_endpoint(&latest_endpoint, "GET", DEFAULT_HUB_TIMEOUT, None, None)
            .await;
        match latest_result {
            Some(value) => {
                let id = value
                    .get("backup_id")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                match id {
                    Some(id) => {
                        info!("📋 Dernier backup trouvé: {id}");
                        backup_id = Some(id);
                    }
                    None => {
                        return hub_error(
                            StatusCode::BAD_GATEWAY,
                            "Le Hub n'a pas retourné d'identifiant de backup",
                        );
                    }
                }
            }
            None => {
                return hub_error(
                    StatusCode::NOT_FOUND,
                    "Aucun backup trouvé sur le Hub pour cette application",
                );
            }
        }
    }
    let backup_id = backup_id.expect("backup_id résolu ci-dessus");

    // 2. Demander au Hub de déclencher la restauration vers cette app
    //    (timeout long — la restauration peut durer).
    let restore_endpoint = format!("/api/apps/{app_slug}/backup/{backup_id}/restore");
    let result = state
        .m2m
        .call_hub_endpoint(
            &restore_endpoint,
            "POST",
            SYNC_FROM_HUB_TIMEOUT,
            None,
            Some(json!({ "clear_existing": clear_existing })),
        )
        .await;

    let Some(result) = result else {
        return hub_error(
            StatusCode::BAD_GATEWAY,
            "Pas de réponse du Hub lors de la restauration",
        );
    };
    if result.get("error").is_some()
        || result.get("success").and_then(Value::as_bool) == Some(false)
    {
        let error_msg = result
            .get("error")
            .and_then(Value::as_str)
            .or_else(|| result.get("message").and_then(Value::as_str))
            .unwrap_or("Erreur inconnue");
        return hub_error(StatusCode::BAD_GATEWAY, format!("Erreur Hub: {error_msg}"));
    }

    // 3. Retourner le résultat de la restauration (format générique + compat).
    let hub_total_tables = result
        .get("total_tables")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let hub_total_imported = result
        .get("total_imported")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    info!(
        "✅ Restauration générique depuis le Hub terminée: \
         {hub_total_tables} tables, {hub_total_imported} importés"
    );
    let mut response = Map::new();
    response.insert(
        "success".to_string(),
        result
            .get("success")
            .and_then(Value::as_bool)
            .unwrap_or(true)
            .into(),
    );
    response.insert(
        "message".to_string(),
        Value::String(
            result
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Restauration terminée depuis le Hub")
                .to_string(),
        ),
    );
    response.insert(
        "format_version".to_string(),
        Value::String(
            result
                .get("format_version")
                .and_then(Value::as_str)
                .unwrap_or(super::FORMAT_VERSION)
                .to_string(),
        ),
    );
    response.insert(
        "tables_restored".to_string(),
        result
            .get("tables_restored")
            .cloned()
            .unwrap_or_else(|| json!({})),
    );
    response.insert(
        "total_tables".to_string(),
        result
            .get("total_tables")
            .cloned()
            .unwrap_or_else(|| json!(0)),
    );
    response.insert(
        "total_imported".to_string(),
        result
            .get("total_imported")
            .cloned()
            .unwrap_or_else(|| json!(0)),
    );
    response.insert(
        "total_updated".to_string(),
        result
            .get("total_updated")
            .cloned()
            .unwrap_or_else(|| json!(0)),
    );
    response.insert(
        "total_skipped".to_string(),
        result
            .get("total_skipped")
            .cloned()
            .unwrap_or_else(|| json!(0)),
    );
    response.insert(
        "files_restored".to_string(),
        result
            .get("files_restored")
            .cloned()
            .unwrap_or_else(|| json!(0)),
    );
    response.insert(
        "errors".to_string(),
        result.get("errors").cloned().unwrap_or_else(|| json!([])),
    );
    response.insert(
        "warnings".to_string(),
        result.get("warnings").cloned().unwrap_or_else(|| json!([])),
    );
    // Compatibilité avec l'ancien format (parité backup.py:1368-1374).
    response.insert(
        "items_restored".to_string(),
        result
            .get("items_restored")
            .cloned()
            .unwrap_or_else(|| json!(0)),
    );
    response.insert(
        "preferences_restored".to_string(),
        result
            .get("preferences_restored")
            .cloned()
            .unwrap_or_else(|| json!(0)),
    );
    response.insert(
        "items_skipped".to_string(),
        result
            .get("items_skipped")
            .cloned()
            .unwrap_or_else(|| json!(0)),
    );
    response.insert(
        "files_skipped".to_string(),
        result
            .get("files_skipped")
            .cloned()
            .unwrap_or_else(|| json!(0)),
    );
    Json(Value::Object(response)).into_response()
}
