// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

//! Création du backup — parité `create_backup` (routes/backup.py:681-826) :
//! data.json écrit SUR DISQUE table par table (batchs EXPORT_BATCH_SIZE —
//! RAM bornée), ZIP streaming (data.json copié par chunks, binaires
//! compressés en flux), stockage `storage/_system/backups/backup_<id>.zip`,
//! checksum SHA-256 du ZIP.

use std::io::Write;
use std::path::PathBuf;

use futures_util::StreamExt;
use serde_json::{Map, Value};
use sqlx::{PgConnection, Row};
use tracing::{error, info};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use super::{
    backup_zip_path, backups_dir, compute_checksum_file, get_all_tables, isoformat_utc,
    storage_root, EXPORT_BATCH_SIZE, FORMAT_VERSION,
};
use crate::state::AppState;

/// Crée un backup complet. Découvre automatiquement toutes les tables de la
/// base et exporte toutes les données sans configuration préalable.
/// Retourne la réponse (shape `create_backup`, backup.py:805-826).
pub(crate) async fn create_backup(state: &AppState, created_by: &str) -> Result<Value, String> {
    let backup_id = uuid::Uuid::new_v4().to_string();
    let created_at = isoformat_utc(chrono::Utc::now());
    info!("📦 Création du backup générique {backup_id} par {created_by}");

    let mut conn = state
        .pool
        .acquire()
        .await
        .map_err(|err| format!("Base de données indisponible: {err}"))?;

    // 1. Découvrir toutes les tables de la base.
    let tables = get_all_tables(&mut *conn)
        .await
        .map_err(|err| err.to_string())?;
    info!("📊 Tables découvertes: {tables:?}");

    // Métadonnées — ordre figé backup.py:703-719 (preserve_order).
    let mut metadata = Map::new();
    metadata.insert("backup_id".to_string(), Value::String(backup_id.clone()));
    metadata.insert(
        "app_slug".to_string(),
        Value::String(state.cfg.app_slug.clone()),
    );
    metadata.insert(
        "app_version".to_string(),
        Value::String(state.cfg.app_version()),
    );
    metadata.insert("created_at".to_string(), Value::String(created_at.clone()));
    metadata.insert(
        "created_by".to_string(),
        Value::String(created_by.to_string()),
    );
    metadata.insert(
        "format_version".to_string(),
        Value::String(FORMAT_VERSION.to_string()),
    );
    metadata.insert(
        "tables".to_string(),
        Value::Array(tables.iter().cloned().map(Value::String).collect()),
    );
    // Extras embarqués sous extra/ (register_backup_extra_files) — aucun
    // registre d'extras en v1 Rust : liste vide, forme supportée au restore.
    metadata.insert("extra_files".to_string(), Value::Array(Vec::new()));

    // 2. data.json écrit sur DISQUE table par table, lignes par batchs
    //    (RAM bornée : ni fetchall des tables, ni dump complet en string).
    let storage = storage_root(&state.cfg);
    std::fs::create_dir_all(&storage).map_err(|err| err.to_string())?;
    let tmp_json_path = storage.join(format!("backup_{backup_id}_tmp.json"));
    let tmp_zip_path = storage.join(format!("backup_{backup_id}_tmp.zip"));

    let result = build_backup(
        &mut *conn,
        state,
        &metadata,
        &tables,
        &tmp_json_path,
        &tmp_zip_path,
    )
    .await;

    let (table_stats, files_added, extras_added) = match result {
        Ok(inner) => inner,
        Err(err) => {
            let _ = std::fs::remove_file(&tmp_json_path);
            let _ = std::fs::remove_file(&tmp_zip_path);
            return Err(err);
        }
    };

    let total_size = std::fs::metadata(&tmp_zip_path)
        .map(|m| m.len())
        .map_err(|err| err.to_string())?;
    let checksum = compute_checksum_file(&tmp_zip_path).map_err(|err| err.to_string())?;

    // 5. Stocker le backup (renommage = copie atomique même filesystem).
    let final_path =
        backup_zip_path(&state.cfg, &backup_id).ok_or_else(|| "backup_id invalide".to_string())?;
    std::fs::create_dir_all(backups_dir(&state.cfg)).map_err(|err| err.to_string())?;
    std::fs::rename(&tmp_zip_path, &final_path).map_err(|err| err.to_string())?;
    let _ = std::fs::remove_file(&tmp_json_path);

    let total_rows: u64 = table_stats.values().filter_map(Value::as_u64).sum();
    let non_empty: Vec<&String> = table_stats
        .iter()
        .filter(|(_, c)| c.as_u64().unwrap_or(0) > 0)
        .map(|(t, _)| t)
        .collect();
    info!(
        "✅ Backup générique {backup_id} créé: {} tables, {} enregistrements total, \
         {files_added} fichiers ({})",
        table_stats.len(),
        total_rows,
        super::human_bytes(total_size),
    );
    info!("   Tables avec données: {non_empty:?}");

    // Réponse (shape exacte backup.py:805-826, ordre des clés figé).
    let mut metadata_response = Map::new();
    metadata_response.insert("backup_id".to_string(), Value::String(backup_id.clone()));
    metadata_response.insert(
        "app_slug".to_string(),
        Value::String(state.cfg.app_slug.clone()),
    );
    metadata_response.insert(
        "app_version".to_string(),
        Value::String(state.cfg.app_version()),
    );
    metadata_response.insert("created_at".to_string(), Value::String(created_at));
    metadata_response.insert(
        "created_by".to_string(),
        Value::String(created_by.to_string()),
    );
    metadata_response.insert(
        "format_version".to_string(),
        Value::String(FORMAT_VERSION.to_string()),
    );
    metadata_response.insert(
        "total_tables".to_string(),
        Value::from(table_stats.len() as u64),
    );
    metadata_response.insert("total_rows".to_string(), Value::from(total_rows));
    metadata_response.insert("total_files".to_string(), Value::from(files_added));
    metadata_response.insert("extra_files_count".to_string(), Value::from(extras_added));
    metadata_response.insert("total_size_bytes".to_string(), Value::from(total_size));
    metadata_response.insert(
        "total_size_human".to_string(),
        Value::String(super::human_bytes(total_size)),
    );
    metadata_response.insert("includes_files".to_string(), Value::Bool(files_added > 0));
    metadata_response.insert("checksum".to_string(), Value::String(checksum));
    metadata_response.insert("table_stats".to_string(), Value::Object(table_stats));

    let mut response = Map::new();
    response.insert("success".to_string(), Value::Bool(true));
    response.insert(
        "message".to_string(),
        Value::String("Backup créé avec succès".to_string()),
    );
    response.insert("metadata".to_string(), Value::Object(metadata_response));
    response.insert(
        "download_url".to_string(),
        Value::String(format!("/api/admin/backup/download?backup_id={backup_id}")),
    );
    Ok(Value::Object(response))
}

/// Pipeline complet : data.json streaming → ZIP → stats. Retourne
/// (table_stats, fichiers ajoutés, extras ajoutés).
async fn build_backup(
    conn: &mut PgConnection,
    state: &AppState,
    metadata: &Map<String, Value>,
    tables: &[String],
    tmp_json_path: &std::path::Path,
    tmp_zip_path: &std::path::Path,
) -> Result<(Map<String, Value>, u64, u64), String> {
    // Stats par table : COUNT(*) avant l'export (metadata écrite en premier).
    let mut table_stats = Map::new();
    for table in tables {
        let count = super::table_row_count(&mut *conn, table)
            .await
            .map_err(|err| err.to_string())?
            .max(0) as u64;
        table_stats.insert(table.clone(), Value::from(count));
    }

    let json_file = std::fs::File::create(tmp_json_path).map_err(|err| err.to_string())?;
    let mut writer = std::io::BufWriter::new(json_file);

    // metadata_complete = {**metadata, "table_stats"} (ordre préservé).
    let mut metadata_complete = metadata.clone();
    metadata_complete.insert(
        "table_stats".to_string(),
        Value::Object(table_stats.clone()),
    );
    write!(writer, "{{\n  \"metadata\": ").map_err(|err| err.to_string())?;
    serde_json::to_writer(&mut writer, &Value::Object(metadata_complete))
        .map_err(|err| err.to_string())?;
    write!(writer, ",\n  \"data\": {{").map_err(|err| err.to_string())?;

    let mut first_table = true;
    for table in tables {
        let prefix = if first_table { "" } else { ",\n" };
        first_table = false;
        let key = Value::String(table.clone()).to_string();
        write!(writer, "{prefix}    {key}: [").map_err(|err| err.to_string())?;

        // fix I2 : les colonnes NUMERIC sont CASTées en text dans le SELECT
        // (fidélité exacte — PG text ≡ str(Decimal) asyncpg, y compris NaN/
        // Infinity/précision > 96-bit mantisse que rust_decimal rejette en
        // binaire) ; serialize_row les remappe en marker decimal.
        let columns = super::get_table_columns(&mut *conn, table)
            .await
            .map_err(|err| err.to_string())?;
        let numeric_text: std::collections::HashSet<String> = columns
            .iter()
            .filter(|c| c.data_type == "numeric" || c.data_type == "decimal")
            .map(|c| c.name.clone())
            .collect();
        let select = if numeric_text.is_empty() {
            format!("SELECT * FROM \"{table}\"")
        } else {
            let exprs: Vec<String> = columns
                .iter()
                .map(|c| {
                    if numeric_text.contains(&c.name) {
                        format!("CAST(\"{}\" AS text) AS \"{}\"", c.name, c.name)
                    } else {
                        format!("\"{}\"", c.name)
                    }
                })
                .collect();
            format!("SELECT {} FROM \"{table}\"", exprs.join(", "))
        };

        // Streaming côté driver : batchs de EXPORT_BATCH_SIZE lignes, la
        // table n'est jamais fetchallée en RAM (parité yield_per).
        let mut stream = sqlx::query(&select).fetch(&mut *conn);
        let mut first_row = true;
        let mut batch = 0usize;
        loop {
            let next = {
                let mut pinned = std::pin::pin!(&mut stream);
                pinned.next().await
            };
            let Some(row) = next else { break };
            let row = row.map_err(|err| err.to_string())?;
            let separator = if first_row { "\n      " } else { ",\n      " };
            first_row = false;
            let line = super::serialize_row(&row, &numeric_text).to_string();
            write!(writer, "{separator}{line}").map_err(|err| err.to_string())?;
            batch += 1;
            if batch >= EXPORT_BATCH_SIZE {
                batch = 0;
                writer.flush().map_err(|err| err.to_string())?;
            }
        }
        write!(writer, "\n    ]").map_err(|err| err.to_string())?;
    }
    write!(writer, "\n  }}\n}}")
        .and_then(|_| writer.flush())
        .map_err(|err| err.to_string())?;
    drop(writer);

    // 3. Chemins des fichiers uploadés à inclure (liste légère).
    //    BACKUP_INCLUDE_FILES=false : binaires exclus — la table
    //    uploaded_files (chemins) reste dans data.json.
    let mut file_relative_paths: Vec<String> = Vec::new();
    if tables.iter().any(|t| t == "uploaded_files") && state.cfg.backup_include_files {
        let rows = sqlx::query("SELECT relative_path FROM uploaded_files")
            .fetch_all(&mut *conn)
            .await
            .map_err(|err| err.to_string())?;
        file_relative_paths = rows
            .into_iter()
            .map(|row| row.get::<String, _>(0))
            .filter(|p| !p.is_empty())
            .collect();
    }

    // 4. Créer le fichier ZIP sur disque (streaming — RAM bornée).
    let (files_added, extras_added) = build_backup_zip(
        tmp_zip_path,
        tmp_json_path,
        &file_relative_paths,
        &storage_root(&state.cfg),
    )?;
    Ok((table_stats, files_added, extras_added))
}

/// Écrit le ZIP de backup sur disque en streaming — parité
/// `_build_backup_zip_sync` : data.json copié par chunks (1 Mo), binaires
/// compressés en flux, extras sous `extra/<arcname>` (registre v1 vide).
fn build_backup_zip(
    zip_path: &std::path::Path,
    data_json_path: &std::path::Path,
    file_relative_paths: &[String],
    storage_root_path: &std::path::Path,
) -> Result<(u64, u64), String> {
    let zip_file = std::fs::File::create(zip_path).map_err(|err| err.to_string())?;
    let mut writer = ZipWriter::new(zip_file);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

    // JSON principal : copié depuis le disque par chunks.
    let mut source = std::fs::File::open(data_json_path).map_err(|err| err.to_string())?;
    writer
        .start_file("data.json", options)
        .map_err(|err| err.to_string())?;
    copy_chunks(&mut writer, &mut source).map_err(|err| err.to_string())?;

    // Fichiers binaires : streamés depuis le disque vers l'archive
    // (confinement : le chemin source reste sous le storage — parité
    // StorageManager.resolve_path).
    let mut files_added = 0u64;
    for relative_path in file_relative_paths {
        let Some(source_path) = resolve_storage_path(storage_root_path, relative_path) else {
            error!("⚠️ Chemin storage refusé (traversée ?): {relative_path}");
            continue;
        };
        let Ok(mut source) = std::fs::File::open(&source_path) else {
            error!("⚠️ Impossible de lire {relative_path}");
            continue;
        };
        let arcname = format!("files/{relative_path}");
        writer
            .start_file(&arcname, options)
            .map_err(|err| err.to_string())?;
        copy_chunks(&mut writer, &mut source).map_err(|err| err.to_string())?;
        files_added += 1;
    }

    // Extras déclarés (hors DB/uploads) : aucun registre en v1 Rust — la
    // structure extra/<arcname> est lue au restore si présente dans un ZIP
    // produit par le socle Python.

    writer.finish().map_err(|err| err.to_string())?;
    Ok((files_added, 0))
}

/// Copie par chunks de 1 Mo — parité shutil.copyfileobj (RAM bornée).
fn copy_chunks<W: std::io::Write, R: std::io::Read>(
    mut writer: W,
    reader: &mut R,
) -> std::io::Result<()> {
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        writer.write_all(&buf[..n])?;
    }
    Ok(())
}

/// Résolution confinée d'un chemin relatif du storage — parité
/// `StorageManager.resolve_path` (défense traversée : canonicalisé, doit
/// rester sous la racine ; segments `.`/`..` neutralisés).
fn resolve_storage_path(root: &std::path::Path, relative: &str) -> Option<PathBuf> {
    let mut path = root.to_path_buf();
    for segment in relative.split('/') {
        match segment {
            "" | "." => {}
            ".." => return None,
            s if s.contains('\\') || s.contains('\0') => return None,
            segment => path.push(segment),
        }
    }
    let canonical_root = root.canonicalize().ok()?;
    let canonical = path.canonicalize().ok()?;
    canonical.starts_with(canonical_root).then_some(path)
}
