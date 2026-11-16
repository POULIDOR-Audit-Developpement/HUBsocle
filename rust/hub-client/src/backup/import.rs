// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

//! Restauration depuis un ZIP uploadé — parité `restore_backup` +
//! `_import_table_data` (routes/backup.py:877-1180) :
//! - ordre topologique FK (Kahn) + savepoint PAR LIGNE (une ligne en échec
//!   n'empoisonne pas la transaction) + savepoint PAR TABLE ;
//! - upsert `ON CONFLICT (pk) DO UPDATE SET col=EXCLUDED.col` (sans colonnes
//!   à mettre à jour → `DO NOTHING`) ; `clear_existing=true` → DELETE
//!   préalable (ordre topologique INVERSE, savepoint par DELETE) + INSERT
//!   simple ;
//! - `SET CONSTRAINTS ALL DEFERRED`, `SET session_replication_role = replica`
//!   (rétabli en fin d'import), resync des séquences `setval(pg_get_serial_sequence('t','id'), MAX(id))` ;
//! - restauration des fichiers `files/` vers le storage et des extras
//!   `extra/` vers leur path d'origine ;
//! - réponse = schéma EXACT backup.py:1147-1165 (champs compat inclus).

use std::collections::{HashMap, HashSet};
use std::io::Read;

use serde_json::{Map, Value};
use sqlx::{Connection, PgConnection, Row};
use tracing::{error, info, warn};

use super::{
    get_all_tables, get_fk_dependencies, get_primary_key_columns, get_table_columns,
    is_safe_identifier, placeholder_expr, storage_root, topological_table_order, value_to_cell,
    CellValue, RestoreError, SavepointCounter,
};
use crate::backup::ColumnInfo;
use crate::state::AppState;

/// Colonne cible inconnue (ne doit jamais arriver : les colonnes sont
/// filtrées sur la liste réelle avant le bind).
fn fallback_column() -> ColumnInfo {
    ColumnInfo {
        name: String::new(),
        data_type: "text".to_string(),
    }
}

/// Stats d'import d'une table — parité du dict
/// {"imported", "updated", "skipped", "errors", "errors_detail"}.
#[derive(Debug, Default)]
struct TableStats {
    imported: u64,
    updated: u64,
    skipped: u64,
    errors: u64,
    errors_detail: Vec<String>,
    /// Erreur de table entière (savepoint rollback) — clé "error" de la
    /// réponse Python.
    error: Option<String>,
}

impl TableStats {
    fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("imported".to_string(), Value::from(self.imported));
        map.insert("updated".to_string(), Value::from(self.updated));
        map.insert("skipped".to_string(), Value::from(self.skipped));
        if self.errors > 0 {
            map.insert("errors".to_string(), Value::from(self.errors));
            map.insert(
                "errors_detail".to_string(),
                Value::Array(
                    self.errors_detail
                        .iter()
                        .cloned()
                        .map(Value::String)
                        .collect(),
                ),
            );
        }
        if let Some(err) = &self.error {
            map.insert("error".to_string(), Value::String(err.clone()));
        }
        Value::Object(map)
    }
}

/// Restaure l'application depuis un fichier de backup uploadé (multipart).
pub(crate) async fn restore_backup(
    state: &AppState,
    user_sub: &str,
    mut multipart: axum::extract::Multipart,
) -> Result<Value, RestoreError> {
    // 1. Lire les champs multipart : file (ZIP) + clear_existing (string).
    let mut clear_existing_raw = "false".to_string();
    let mut zip_bytes: Option<Vec<u8>> = None;
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|err| RestoreError::BadRequest(format!("Multipart illisible: {err}")))?
    {
        match field.name().unwrap_or("") {
            "clear_existing" => {
                clear_existing_raw = field
                    .text()
                    .await
                    .map_err(|err| RestoreError::BadRequest(err.to_string()))?;
            }
            "file" => {
                let bytes = field
                    .bytes()
                    .await
                    .map_err(|err| RestoreError::BadRequest(err.to_string()))?;
                zip_bytes = Some(bytes.to_vec());
            }
            _ => {}
        }
    }
    let Some(zip_bytes) = zip_bytes else {
        return Err(RestoreError::BadRequest(
            "Fichier de backup manquant (champ multipart 'file')".to_string(),
        ));
    };
    let clear_existing_bool =
        ["true", "1", "yes", "on"].contains(&clear_existing_raw.to_lowercase().as_str());

    let mut errors: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut tables_restored: Map<String, Value> = Map::new();
    let mut files_restored: u64 = 0;
    let mut extra_files_restored: u64 = 0;

    info!(
        "🔄 Restauration générique démarrée par {user_sub} (clear_existing={clear_existing_bool})"
    );

    // 2. Streamer l'upload vers un fichier temporaire (parité RAM bornée au
    //    chunk) — ZipFile lit ensuite depuis le disque.
    let storage = storage_root(&state.cfg);
    std::fs::create_dir_all(&storage).map_err(|err| RestoreError::Internal(err.to_string()))?;
    let tmp_zip_path = storage.join(format!(
        "restore_{}_tmp.zip",
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
    ));
    std::fs::write(&tmp_zip_path, &zip_bytes)
        .map_err(|err| RestoreError::Internal(err.to_string()))?;

    // Garantit le nettoyage du tmp (parité finally Python).
    struct Cleanup<'a>(&'a std::path::Path);
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(self.0);
        }
    }
    let _cleanup = Cleanup(&tmp_zip_path);

    // 3. Ouvrir le ZIP (BadZipFile → 400, parité HTTPException).
    let zip_file = std::fs::File::open(&tmp_zip_path)
        .map_err(|err| RestoreError::Internal(err.to_string()))?;
    let mut archive = zip::ZipArchive::new(zip_file).map_err(|_| {
        RestoreError::BadRequest("Le fichier uploadé n'est pas un ZIP valide".to_string())
    })?;

    // 4. Lire le JSON principal (data.json manquant/corrompu → 400).
    let mut data_json_file = archive.by_name("data.json").map_err(|_| {
        RestoreError::BadRequest("Fichier de backup invalide: data.json manquant".to_string())
    })?;
    let mut data_json_raw = String::new();
    data_json_file
        .read_to_string(&mut data_json_raw)
        .map_err(|err| RestoreError::Internal(err.to_string()))?;
    let backup_data: Value = serde_json::from_str(&data_json_raw)
        .map_err(|_| RestoreError::BadRequest("Le fichier data.json est corrompu".to_string()))?;
    drop(data_json_file);

    let metadata = backup_data
        .get("metadata")
        .cloned()
        .unwrap_or(Value::Object(Map::new()));
    let data = backup_data
        .get("data")
        .cloned()
        .unwrap_or(Value::Object(Map::new()));
    let format_version = metadata
        .get("format_version")
        .and_then(Value::as_str)
        .unwrap_or("1.0")
        .to_string();

    let backup_id_md = metadata
        .get("backup_id")
        .and_then(Value::as_str)
        .unwrap_or("inconnu");
    let app_slug_md = metadata
        .get("app_slug")
        .and_then(Value::as_str)
        .unwrap_or("?");
    let app_version_md = metadata
        .get("app_version")
        .and_then(Value::as_str)
        .unwrap_or("?");
    info!(
        "📂 Backup {backup_id_md} - App: {app_slug_md}, Version: {app_version_md}, Format: {format_version}"
    );

    // 5. Vérifier la compatibilité app.
    if metadata.get("app_slug").and_then(Value::as_str) != Some(state.cfg.app_slug.as_str()) {
        warnings.push(format!(
            "Le backup provient d'une application différente ({})",
            metadata
                .get("app_slug")
                .and_then(Value::as_str)
                .unwrap_or("?")
        ));
    }

    // 6. Découvrir les tables (backup vs base réelle).
    let backup_tables: Vec<String> = data
        .as_object()
        .map(|obj| obj.keys().cloned().collect())
        .unwrap_or_default();
    info!("📊 Tables dans le backup: {backup_tables:?}");

    let mut conn = state
        .pool
        .acquire()
        .await
        .map_err(|err| RestoreError::Internal(err.to_string()))?;
    let mut tx = conn
        .begin()
        .await
        .map_err(|err| RestoreError::Internal(err.to_string()))?;

    let existing_tables = get_all_tables(&mut *tx)
        .await
        .map_err(|err| RestoreError::Internal(err.to_string()))?;
    info!("📊 Tables existantes dans la base: {existing_tables:?}");

    // 7. Clear existing si demandé — ordre topologique INVERSE + savepoint
    //    par DELETE (backport app-exemple-e 0.4.1 : un parent supprimé avant
    //    ses enfants violait la FK et abortait toute la transaction).
    let fk_deps = get_fk_dependencies(&mut *tx)
        .await
        .map_err(|err| RestoreError::Internal(err.to_string()))?;

    if clear_existing_bool {
        info!("🗑️ Suppression des données existantes...");
        // Différer les contraintes deferrables (PostgreSQL uniquement) ; les
        // FK non-deferrables restent immédiates.
        if let Err(err) = sqlx::query("SET CONSTRAINTS ALL DEFERRED")
            .execute(&mut *tx)
            .await
        {
            warn!("⚠️ SET CONSTRAINTS ALL DEFERRED refusé: {err}");
        }
        let tables_to_clear: Vec<String> = existing_tables
            .iter()
            .filter(|t| backup_tables.contains(t))
            .cloned()
            .collect();
        let ordered_clear = topological_table_order(&tables_to_clear, &fk_deps);
        let mut sp_counter = SavepointCounter::default();
        for table in ordered_clear.iter().rev() {
            let sp_name = sp_counter.next_name();
            if let Err(err) = super::savepoint_begin(&mut *tx, &sp_name).await {
                warnings.push(format!("Impossible de vider {table}: {err}"));
                continue;
            }
            match sqlx::query(&format!("DELETE FROM \"{table}\""))
                .execute(&mut *tx)
                .await
            {
                Ok(_) => {
                    if let Err(err) = super::savepoint_release(&mut *tx, &sp_name).await {
                        warnings.push(format!("Impossible de vider {table}: {err}"));
                    } else {
                        info!("  🗑️ Table {table} vidée");
                    }
                }
                Err(err) => {
                    // SAVEPOINT obligatoire : sans lui, l'échec d'un DELETE
                    // aborterait la transaction entière (transaction préservée).
                    if let Err(rb) = super::savepoint_rollback(&mut *tx, &sp_name).await {
                        warnings.push(format!("Impossible de vider {table}: {rb}"));
                    }
                    warnings.push(format!("Impossible de vider {table}: {err}"));
                    warn!("  ⚠️ Table {table} non vidée (transaction préservée): {err}");
                }
            }
        }
        // PAS de commit ici — tout reste dans la même transaction.
    }

    // 8. Restaurer chaque table — ordre topologique (dépendances FK).
    for table in &backup_tables {
        if !existing_tables.contains(table) {
            warnings.push(format!(
                "Table '{table}' du backup n'existe pas dans la base actuelle"
            ));
        }
    }
    let restore_tables: Vec<String> = backup_tables
        .iter()
        .filter(|t| existing_tables.contains(t))
        .cloned()
        .collect();
    let ordered_tables = topological_table_order(&restore_tables, &fk_deps);
    info!("📊 Ordre d'import topologique: {ordered_tables:?}");

    // Cycles de FK non déferrables : désactiver les triggers FK pendant
    // l'import (rôle superuser requis ; sinon repli sur l'ordre seul).
    let mut replication_disabled = false;
    match sqlx::query("SET session_replication_role = replica")
        .execute(&mut *tx)
        .await
    {
        Ok(_) => replication_disabled = true,
        Err(err) => warn!("⚠️ session_replication_role=replica refusé: {err}"),
    }

    let mut sp_counter = SavepointCounter::default();
    let import_result: Result<(), String> = async {
        for table in &ordered_tables {
            let Some(table_data) = data.get(table).and_then(Value::as_array) else {
                continue;
            };
            if table_data.is_empty() {
                tables_restored.insert(table.clone(), TableStats::default().to_value());
                continue;
            }
            // Savepoint PAR TABLE : une table en échec n'empoisonne pas la
            // transaction des autres (bug app-exemple 06/09/2026).
            let sp_name = sp_counter.next_name();
            if let Err(err) = super::savepoint_begin(&mut *tx, &sp_name).await {
                return Err(err.to_string());
            }
            let stats = import_table_data(
                &mut *tx,
                table,
                table_data,
                clear_existing_bool,
                &mut sp_counter,
            )
            .await;
            match stats {
                Ok(stats) => {
                    if let Err(err) = super::savepoint_release(&mut *tx, &sp_name).await {
                        tables_restored.insert(
                            table.clone(),
                            TableStats {
                                error: Some(err.to_string()),
                                ..Default::default()
                            }
                            .to_value(),
                        );
                        errors.push(format!("Table {table}: {err}"));
                        continue;
                    }
                    let row_errors = stats.errors;
                    tables_restored.insert(table.clone(), stats.to_value());
                    let total = stats.imported + stats.updated;
                    if total > 0 {
                        info!(
                            "  ✓ {table}: {} importés, {} mis à jour, {} ignorés",
                            stats.imported, stats.updated, stats.skipped
                        );
                    }
                    // Agréger les erreurs nested (lignes rejetées) dans le
                    // top-level errors (bug banc AN-7).
                    if row_errors > 0 {
                        let summary = format!(
                            "Table {table}: {row_errors} ligne(s) en échec (le reste est restauré)"
                        );
                        errors.push(summary.clone());
                        warn!("⚠️ Restore: {summary}");
                        for detail in &stats.errors_detail {
                            let entry = format!("Table {table} — {detail}");
                            errors.push(entry.clone());
                            warn!("⚠️ Restore: {entry}");
                        }
                    }
                }
                Err(err) => {
                    // Savepoint rollback : la table échouée n'abîme pas les autres.
                    if let Err(rb) = super::savepoint_rollback(&mut *tx, &sp_name).await {
                        error!("⚠️ Rollback savepoint {table} impossible: {rb}");
                    }
                    errors.push(format!("Table {table}: {err}"));
                    tables_restored.insert(
                        table.clone(),
                        TableStats {
                            error: Some(err),
                            ..Default::default()
                        }
                        .to_value(),
                    );
                }
            }
        }
        Ok(())
    }
    .await;

    if let Err(err) = import_result {
        error!("❌ Erreur restauration: {err}");
        return Err(RestoreError::Internal(format!(
            "Erreur lors de la restauration: {err}"
        )));
    }

    if replication_disabled {
        if let Err(err) = sqlx::query("SET session_replication_role = DEFAULT")
            .execute(&mut *tx)
            .await
        {
            warn!(
                "⚠️ session_replication_role non réinitialisé (transaction abortée) — \
                 la connexion poolée sera recyclée: {err}"
            );
        }
    }

    // Ré-synchroniser les séquences : l'import insère des ids explicites sans
    // avancer les sequences → le prochain INSERT sinon échoue en duplicate
    // key. CHAQUE table est isolée par un savepoint.
    for table in &ordered_tables {
        let sp_name = sp_counter.next_name();
        if super::savepoint_begin(&mut *tx, &sp_name).await.is_err() {
            continue;
        }
        let resync = resync_sequence(&mut *tx, table).await;
        match resync {
            Ok(true) => {
                let _ = super::savepoint_release(&mut *tx, &sp_name).await;
            }
            _ => {
                // Table sans colonne 'id' ou sans séquence : rollback + skip.
                let _ = super::savepoint_rollback(&mut *tx, &sp_name).await;
            }
        }
    }

    // 9. Restaurer les fichiers binaires (files/<owner>/<category>/<fichier>).
    let mut file_entries: Vec<String> = archive
        .file_names()
        .filter(|n| n.starts_with("files/") && !n.ends_with('/'))
        .map(str::to_string)
        .collect();
    file_entries.sort();
    for file_path in file_entries {
        let relative_path = file_path
            .strip_prefix("files/")
            .unwrap_or(&file_path)
            .to_string();
        let restored = (|| -> Result<(), String> {
            let mut entry = archive.by_name(&file_path).map_err(|err| err.to_string())?;
            let mut content = Vec::new();
            entry
                .read_to_end(&mut content)
                .map_err(|err| err.to_string())?;
            // Extraire owner/category du chemin (parité backup.py:1113-1121).
            let parts: Vec<&str> = relative_path.split('/').collect();
            let (owner, category, filename) = if parts.len() >= 2 {
                (
                    parts[0].to_string(),
                    parts[1].to_string(),
                    if parts.len() > 2 {
                        parts[2..].join("/")
                    } else {
                        parts.last().unwrap().to_string()
                    },
                )
            } else {
                (
                    "_restored".to_string(),
                    "general".to_string(),
                    relative_path.clone(),
                )
            };
            save_bytes_to_storage(&storage, &owner, &category, &filename, &content)
        })();
        match restored {
            Ok(()) => files_restored += 1,
            Err(err) => errors.push(format!("Fichier {file_path}: {err}")),
        }
    }

    // 9bis. Restaurer les extras (extra/<arcname> → path d'origine metadata).
    let metadata_extras: HashMap<String, String> = metadata
        .get("extra_files")
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|e| {
                    let arcname = e.get("arcname").and_then(Value::as_str)?;
                    let path = e.get("path").and_then(Value::as_str)?;
                    Some((arcname.to_string(), path.to_string()))
                })
                .collect()
        })
        .unwrap_or_default();
    let extra_entries: Vec<String> = archive
        .file_names()
        .filter(|n| n.starts_with("extra/") && !n.ends_with('/'))
        .map(str::to_string)
        .collect();
    for zip_entry in extra_entries {
        let arcname = zip_entry
            .strip_prefix("extra/")
            .unwrap_or(&zip_entry)
            .to_string();
        let Some(target) = metadata_extras.get(&arcname) else {
            warnings.push(format!(
                "Extra {arcname}: absent des metadata du backup, ignoré"
            ));
            continue;
        };
        match write_extra_to_target(&mut archive, &zip_entry, std::path::Path::new(target)) {
            Ok(()) => extra_files_restored += 1,
            Err(err) => {
                warnings.push(format!("Extra {arcname}: {err}"));
                warn!("⚠️ Restore: extra {arcname} non restauré: {err}");
            }
        }
    }

    tx.commit()
        .await
        .map_err(|err| RestoreError::Internal(err.to_string()))?;

    // 10. Totaux + réponse — schéma EXACT backup.py:1147-1165.
    let total_imported: u64 = tables_restored
        .values()
        .filter_map(|t| t.get("imported").and_then(Value::as_u64))
        .sum();
    let total_updated: u64 = tables_restored
        .values()
        .filter_map(|t| t.get("updated").and_then(Value::as_u64))
        .sum();
    let total_skipped: u64 = tables_restored
        .values()
        .filter_map(|t| t.get("skipped").and_then(Value::as_u64))
        .sum();

    info!(
        "✅ Restauration terminée: {} tables, {total_imported} importés, \
         {total_updated} mis à jour, {files_restored} fichiers",
        tables_restored.len(),
    );

    let message = if errors.is_empty() {
        "Restauration terminée avec succès".to_string()
    } else {
        "Restauration terminée avec des erreurs".to_string()
    };

    // Champs compat ancien format (tables items/user_preferences du
    // template 2.x) — parité tables_restored.get("items", {}).get("imported", 0).
    let compat = |table: &str, key: &str| -> u64 {
        tables_restored
            .get(table)
            .and_then(|t| t.get(key))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    };

    let mut response = Map::new();
    response.insert("success".to_string(), Value::Bool(errors.is_empty()));
    response.insert("message".to_string(), Value::String(message));
    response.insert("format_version".to_string(), Value::String(format_version));
    response.insert(
        "tables_restored".to_string(),
        Value::Object(tables_restored.clone()),
    );
    response.insert(
        "total_tables".to_string(),
        Value::from(tables_restored.len() as u64),
    );
    response.insert("total_imported".to_string(), Value::from(total_imported));
    response.insert("total_updated".to_string(), Value::from(total_updated));
    response.insert("total_skipped".to_string(), Value::from(total_skipped));
    response.insert("files_restored".to_string(), Value::from(files_restored));
    response.insert(
        "extra_files_restored".to_string(),
        Value::from(extra_files_restored),
    );
    response.insert(
        "errors".to_string(),
        Value::Array(errors.iter().cloned().map(Value::String).collect()),
    );
    response.insert(
        "warnings".to_string(),
        Value::Array(warnings.iter().cloned().map(Value::String).collect()),
    );
    response.insert(
        "items_restored".to_string(),
        Value::from(compat("items", "imported")),
    );
    response.insert(
        "preferences_restored".to_string(),
        Value::from(compat("user_preferences", "imported")),
    );
    response.insert(
        "items_skipped".to_string(),
        Value::from(compat("items", "skipped")),
    );
    response.insert("files_skipped".to_string(), Value::from(0));
    Ok(Value::Object(response))
}

/// Importe les données d'une table — parité `_import_table_data` : upsert
/// ON CONFLICT (pk), savepoint par ligne, stats par ligne.
async fn import_table_data(
    tx: &mut PgConnection,
    table: &str,
    data: &[Value],
    clear_existing: bool,
    sp_counter: &mut SavepointCounter,
) -> Result<TableStats, String> {
    let mut stats = TableStats::default();
    if data.is_empty() {
        return Ok(stats);
    }

    // PK + colonnes existantes.
    let pk_columns = get_primary_key_columns(&mut *tx, table)
        .await
        .map_err(|err| err.to_string())?;
    let columns_info = get_table_columns(&mut *tx, table)
        .await
        .map_err(|err| err.to_string())?;
    let by_name: HashMap<String, ColumnInfo> = columns_info
        .iter()
        .map(|c| (c.name.clone(), c.clone()))
        .collect();
    let existing_columns: HashSet<&str> = columns_info.iter().map(|c| c.name.as_str()).collect();

    // Supprimer les données existantes si demandé (INSERT simple ensuite).
    if clear_existing {
        sqlx::query(&format!("DELETE FROM \"{table}\""))
            .execute(&mut *tx)
            .await
            .map_err(|err| err.to_string())?;
    }

    for (row_idx, row_data) in data.iter().enumerate() {
        // Désérialiser les markers + filtrer les colonnes existantes (parité :
        // _deserialize_value puis filtre is_safe_identifier + colonnes réelles).
        let Some(row_obj) = row_data.as_object() else {
            stats.skipped += 1;
            continue;
        };
        let mut filtered: Vec<(String, Value)> = Vec::new();
        for (key, value) in row_obj {
            if existing_columns.contains(key.as_str()) && is_safe_identifier(key) {
                filtered.push((key.clone(), value.clone()));
            }
        }
        if filtered.is_empty() {
            stats.skipped += 1;
            continue;
        }

        // Construire le INSERT (upsert ON CONFLICT si PK et pas de clear).
        // Les cellules sont résolues AVANT les placeholders : l'expression SQL
        // du paramètre dépend du couple (cellule, type cible) — fix I2, texte
        // NUMERIC non-Decimal (NaN/Infinity) → CAST($n AS numeric).
        let columns: Vec<String> = filtered.iter().map(|(c, _)| c.clone()).collect();
        let cells: Vec<CellValue> = filtered
            .iter()
            .map(|(column, value)| {
                let target = by_name.get(column).cloned().unwrap_or_else(fallback_column);
                value_to_cell(value, &target)
            })
            .collect();
        let placeholders: Vec<String> = cells
            .iter()
            .enumerate()
            .map(|(i, cell)| {
                let target = by_name
                    .get(&columns[i])
                    .cloned()
                    .unwrap_or_else(fallback_column);
                placeholder_expr(i + 1, cell, &target)
            })
            .collect();
        let mut query = format!(
            "INSERT INTO \"{table}\" ({}) VALUES ({})",
            columns
                .iter()
                .map(|c| format!("\"{c}\""))
                .collect::<Vec<_>>()
                .join(", "),
            placeholders.join(", "),
        );
        if !pk_columns.is_empty() && !clear_existing {
            let update_cols: Vec<&String> =
                columns.iter().filter(|c| !pk_columns.contains(c)).collect();
            let pk_list: Vec<String> = pk_columns.iter().map(|c| format!("\"{c}\"")).collect();
            if !update_cols.is_empty() {
                let update_set: Vec<String> = update_cols
                    .iter()
                    .map(|c| format!("\"{c}\" = EXCLUDED.\"{c}\""))
                    .collect();
                query.push_str(&format!(
                    " ON CONFLICT ({}) DO UPDATE SET {}",
                    pk_list.join(", "),
                    update_set.join(", ")
                ));
            } else {
                // Pas de colonnes à mettre à jour : ignorer les conflits.
                query.push_str(&format!(" ON CONFLICT ({}) DO NOTHING", pk_list.join(", ")));
            }
        }

        // Savepoint PAR LIGNE : une ligne en échec (FK, NOT NULL…) ne pousse
        // pas la transaction dans un état aborté en cascade.
        let sp_name = sp_counter.next_name();
        if super::savepoint_begin(&mut *tx, &sp_name)
            .await
            .map_err(|err| err.to_string())
            .is_err()
        {
            return Err("SAVEPOINT impossible".to_string());
        }
        let mut statement = sqlx::query(&query);
        for (i, cell) in cells.iter().enumerate() {
            let target = by_name
                .get(&columns[i])
                .cloned()
                .unwrap_or_else(fallback_column);
            // Bind réutilisé tel quel — l'ordre cells[] suit les placeholders.
            statement = super::bind_cell(statement, cell, &target);
        }
        match statement.execute(&mut *tx).await {
            Ok(_) => {
                if let Err(err) = super::savepoint_release(&mut *tx, &sp_name).await {
                    stats.errors += 1;
                    stats.errors_detail.push(format!(
                        "ligne {}: {}",
                        row_ref(row_data, row_idx),
                        err
                    ));
                } else {
                    stats.imported += 1;
                }
            }
            Err(err) => {
                if let Err(rb) = super::savepoint_rollback(&mut *tx, &sp_name).await {
                    return Err(rb.to_string());
                }
                stats.errors += 1;
                stats
                    .errors_detail
                    .push(format!("ligne {}: {}", row_ref(row_data, row_idx), err));
            }
        }
    }
    Ok(stats)
}

fn row_ref(row_data: &Value, row_idx: usize) -> String {
    // Parité : row_data.get("id", f"#{row_idx}").
    match row_data.get("id") {
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
        None => format!("#{row_idx}"),
    }
}

/// Resync de la séquence id d'une table — parité backup.py:1082-1112.
/// Ok(true) = resync fait, Ok(false) = rien à faire (pas de colonne id /
/// pas de séquence), Err = échec (savepoint rollback par l'appelant).
async fn resync_sequence(tx: &mut PgConnection, table: &str) -> Result<bool, String> {
    // Colonne 'id' présente ?
    let col = sqlx::query(
        "SELECT 1 FROM information_schema.columns \
         WHERE table_schema = 'public' AND table_name = $1 AND column_name = 'id'",
    )
    .bind(table)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    if col.is_none() {
        return Ok(false);
    }
    // Séquence derrière la colonne id (serial/identity).
    let seq_row = sqlx::query(&format!(
        "SELECT pg_get_serial_sequence('\"{table}\"', 'id')"
    ))
    .fetch_one(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    let seq_name: Option<String> = seq_row.try_get(0).map_err(|err| err.to_string())?;
    let Some(seq_name) = seq_name else {
        return Ok(false);
    };
    // seq_name provient de pg_get_serial_sequence (catalogue) — pas d'entrée
    // utilisateur ; interpolation sûre.
    sqlx::query(&format!(
        "SELECT setval('{seq_name}', COALESCE((SELECT MAX(id) FROM \"{table}\"), 1))"
    ))
    .execute(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    Ok(true)
}

/// Écrit un fichier du storage : `storage/<owner>/<category>/<filename>` —
/// parité StorageManager.save_bytes (sanitize + confinement).
fn save_bytes_to_storage(
    storage_root: &std::path::Path,
    owner: &str,
    category: &str,
    filename: &str,
    data: &[u8],
) -> Result<(), String> {
    let safe_owner = sanitize_segment(owner);
    let safe_category = sanitize_segment(category);
    let safe_filename = sanitize_filename(filename);
    if safe_owner.is_empty() || safe_category.is_empty() {
        return Err(format!(
            "Chemin de storage invalide (owner/category vides): {owner:?}/{category:?}"
        ));
    }
    let dir = storage_root.join(&safe_owner).join(&safe_category);
    std::fs::create_dir_all(&dir).map_err(|err| err.to_string())?;
    let final_path = dir.join(&safe_filename);
    let canonical_root = storage_root.canonicalize().map_err(|err| err.to_string())?;
    let canonical_dir = dir.canonicalize().map_err(|err| err.to_string())?;
    if !canonical_dir.starts_with(&canonical_root) {
        return Err(format!(
            "Chemin hors du storage refusé: {owner:?}/{category:?}"
        ));
    }
    std::fs::write(&final_path, data).map_err(|err| err.to_string())
}

/// Neutralise `.`/`..` et caractères hors [alnum-_.] — parité
/// `_sanitize_path` (100 caractères).
fn sanitize_segment(name: &str) -> String {
    let filtered: String = name
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_' || *c == '.')
        .collect();
    let mut safe = filtered;
    while safe.contains("..") {
        safe = safe.replace("..", ".");
    }
    safe.chars().take(100).collect()
}

/// Parité `_sanitize_filename` : nom nettoyé (200) + extension (10).
fn sanitize_filename(filename: &str) -> String {
    let (name, ext) = match filename.rsplit_once('.') {
        Some((name, ext)) if !name.is_empty() => (name, Some(ext)),
        _ => (filename, None),
    };
    let safe_name: String = name
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_' || *c == '.')
        .take(200)
        .collect();
    let safe_ext: String = ext
        .map(|e| {
            e.chars()
                .filter(|c| c.is_alphanumeric() || *c == '.')
                .take(10)
                .collect()
        })
        .unwrap_or_default();
    if safe_ext.is_empty() {
        safe_name
    } else {
        format!("{safe_name}.{safe_ext}")
    }
}

/// Réécrit un extra/<arcname> à son path d'origine (tmp + rename atomique) —
/// parité backup.py:1127-1144.
fn write_extra_to_target(
    archive: &mut zip::ZipArchive<std::fs::File>,
    zip_entry: &str,
    target: &std::path::Path,
) -> Result<(), String> {
    let mut entry = archive.by_name(zip_entry).map_err(|err| err.to_string())?;
    let mut content = Vec::new();
    entry
        .read_to_end(&mut content)
        .map_err(|err| err.to_string())?;
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|err| err.to_string())?;
    }
    let file_name = target
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let tmp_target = target.with_file_name(format!("{file_name}.restore.tmp"));
    std::fs::write(&tmp_target, &content).map_err(|err| err.to_string())?;
    std::fs::rename(&tmp_target, target).map_err(|err| err.to_string())
}
