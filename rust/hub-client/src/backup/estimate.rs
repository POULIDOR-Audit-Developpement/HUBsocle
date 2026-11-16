// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

//! Estimation backup — parité `estimate_backup` (routes/backup.py:420-502) :
//! 400 B/ligne, ×1.1 (overhead JSON+ZIP), 10 MB/s, warning au-delà de 100 Mo
//! puis 1 Go ; stats storage par catégorie et type MIME.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{Map, Value};
use sqlx::Row;

use super::{
    get_all_tables, human_bytes, human_duration, table_row_count, BYTES_PER_ROW_AVG,
    BYTES_PER_SECOND_ESTIMATE,
};
use crate::state::AppState;

/// Estime la taille et la durée d'un backup complet. Découvre
/// AUTOMATIQUEMENT toutes les tables et compte les enregistrements.
pub(crate) async fn estimate_backup(state: &AppState) -> Result<Value, String> {
    let mut conn = state
        .pool
        .acquire()
        .await
        .map_err(|err| format!("Base de données indisponible: {err}"))?;

    // Découvrir toutes les tables + compter les enregistrements par table.
    let tables = get_all_tables(&mut *conn)
        .await
        .map_err(|err| err.to_string())?;
    let mut tables_stats: Map<String, Value> = Map::new();
    let mut total_rows: u64 = 0;
    for table in &tables {
        let count = table_row_count(&mut *conn, table)
            .await
            .map_err(|err| err.to_string())?
            .max(0) as u64;
        tables_stats.insert(table.clone(), Value::from(count));
        total_rows += count;
    }

    // Taille DB estimée (400 B/ligne).
    let db_size = total_rows * BYTES_PER_ROW_AVG;

    // Taille réelle des fichiers uploadés (si la table existe).
    // BACKUP_INCLUDE_FILES=false : binaires exclus du ZIP → files_size=0.
    let mut files_size: u64 = 0;
    let mut files_count: u64 = 0;
    if tables.iter().any(|t| t == "uploaded_files") && state.cfg.backup_include_files {
        if let Ok(row) = sqlx::query("SELECT COALESCE(SUM(size), 0), COUNT(*) FROM uploaded_files")
            .fetch_one(&mut *conn)
            .await
        {
            files_size = row.get::<i64, _>(0).max(0) as u64;
            files_count = row.get::<i64, _>(1).max(0) as u64;
        }
    }

    // Stats du storage — parité storage_manager.get_storage_stats().
    let storage_stats = get_storage_stats(&state.cfg.uploads_dir);
    let files_by_category = storage_stats
        .get("by_category")
        .cloned()
        .unwrap_or_default();
    let files_by_mime_type = storage_stats
        .get("by_mime_type")
        .cloned()
        .unwrap_or_default();

    // Taille totale (overhead JSON + ZIP ~10%), durée à 10 MB/s.
    let total_size = ((db_size + files_size) as f64 * 1.1) as u64;
    let duration = total_size as f64 / BYTES_PER_SECOND_ESTIMATE as f64;

    // Warning si volumineux (parité des messages, l.478-481).
    let warning = if total_size > 1024 * 1024 * 1024 {
        Value::from("⚠️ Backup très volumineux (> 1 GB). Considérez un backup incrémental.")
    } else if total_size > 100 * 1024 * 1024 {
        Value::from("Backup volumineux détecté. L'opération peut prendre plusieurs minutes.")
    } else {
        Value::Null
    };

    // Shape exacte estimate (backup.py:481-502) — ordre des clés figé.
    let mut response = Map::new();
    response.insert("tables".to_string(), Value::Object(tables_stats));
    response.insert("total_tables".to_string(), Value::from(tables.len() as u64));
    response.insert("total_rows".to_string(), Value::from(total_rows));
    response.insert("total_files".to_string(), Value::from(files_count));
    // Extras déclarés (register_backup_extra_files) — aucun en v1 Rust :
    // liste vide (la forme d'entrée arcname/path/exists/size_bytes est
    // supportée par le restore).
    response.insert("extra_files".to_string(), Value::Array(Vec::new()));
    response.insert("database_size_bytes".to_string(), Value::from(db_size));
    response.insert("files_size_bytes".to_string(), Value::from(files_size));
    response.insert("total_size_bytes".to_string(), Value::from(total_size));
    response.insert(
        "total_size_human".to_string(),
        Value::String(human_bytes(total_size)),
    );
    response.insert(
        "estimated_duration_seconds".to_string(),
        serde_json::Number::from_f64(duration)
            .map(Value::Number)
            .unwrap_or(Value::Null),
    );
    response.insert(
        "estimated_duration_human".to_string(),
        Value::String(human_duration(duration)),
    );
    response.insert("files_by_category".to_string(), files_by_category);
    response.insert("files_by_mime_type".to_string(), files_by_mime_type);
    response.insert("warning".to_string(), warning);
    Ok(Value::Object(response))
}

/// Stats du storage — parité `StorageManager.get_storage_stats` : total,
/// par owner, par category, par type MIME (mimetypes.guess_type).
pub(crate) fn get_storage_stats(base_path: &str) -> BTreeMap<String, Value> {
    let mut total_files: u64 = 0;
    let mut total_size: u64 = 0;
    let mut by_owner: BTreeMap<String, u64> = BTreeMap::new();
    let mut by_category: BTreeMap<String, u64> = BTreeMap::new();
    let mut by_mime_type: BTreeMap<String, u64> = BTreeMap::new();

    let root = Path::new(base_path);
    if !root.is_dir() {
        let mut out = BTreeMap::new();
        out.insert("total_files".to_string(), Value::from(0));
        out.insert("total_size".to_string(), Value::from(0));
        out.insert(
            "total_size_human".to_string(),
            Value::String("0.0 B".to_string()),
        );
        out.insert("by_owner".to_string(), Value::Object(Map::new()));
        out.insert("by_category".to_string(), Value::Object(Map::new()));
        out.insert("by_mime_type".to_string(), Value::Object(Map::new()));
        return out;
    }

    walk_storage(root, &mut |path, size| {
        total_files += 1;
        total_size += size;
        let relative = path.strip_prefix(root).unwrap_or(path);
        let parts: Vec<String> = relative
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        if let Some(owner) = parts.first() {
            *by_owner.entry(owner.to_string()).or_default() += size;
        }
        if let Some(category) = parts.get(1) {
            *by_category.entry(category.to_string()).or_default() += size;
        }
        let filename = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let mime = guess_mime_type(&filename);
        *by_mime_type.entry(mime).or_default() += size;
    });

    let mut out = BTreeMap::new();
    out.insert("total_files".to_string(), Value::from(total_files));
    out.insert("total_size".to_string(), Value::from(total_size));
    out.insert(
        "total_size_human".to_string(),
        Value::String(human_bytes(total_size)),
    );
    out.insert("by_owner".to_string(), to_value_map(by_owner));
    out.insert("by_category".to_string(), to_value_map(by_category));
    out.insert("by_mime_type".to_string(), to_value_map(by_mime_type));
    out
}

fn to_value_map(map: BTreeMap<String, u64>) -> Value {
    let mut out = Map::new();
    for (key, value) in map {
        out.insert(key, Value::from(value));
    }
    Value::Object(out)
}

fn walk_storage(dir: &Path, visit: &mut impl FnMut(&Path, u64)) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            walk_storage(&path, visit);
        } else if path.is_file() {
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            visit(&path, size);
        }
    }
}

/// Approximation de `mimetypes.guess_type` pour les extensions courantes ;
/// défaut `application/octet-stream` (parité du fallback).
fn guess_mime_type(filename: &str) -> String {
    let ext = filename
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if ext == filename.to_ascii_lowercase() && !filename.contains('.') {
        return "application/octet-stream".to_string();
    }
    match ext.as_str() {
        "txt" | "log" => "text/plain",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "csv" => "text/csv",
        "md" => "text/markdown",
        "xml" => "text/xml",
        "json" => "application/json",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "gz" | "gzip" => "application/gzip",
        "tar" => "application/x-tar",
        "js" => "application/javascript",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "ico" => "image/vnd.microsoft.icon",
        "mp3" => "audio/mpeg",
        "ogg" => "audio/ogg",
        "wav" => "audio/x-wav",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        _ => "application/octet-stream",
    }
    .to_string()
}
