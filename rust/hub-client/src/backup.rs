// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

//! Backup/restore au FORMAT COFFRE 3.0 — parité stricte
//! `hub_socle/routes/backup.py` (compatibilité hubctl vault sans y toucher).
//!
//! Les 8 endpoints `/api/admin` gated `require_role(ADMIN)` :
//! - `GET  /api/admin/backup/estimate` — estimation taille/durée ([`estimate`]) ;
//! - `POST /api/admin/backup` — création ZIP ([`export`]) ;
//! - `GET  /api/admin/backup/download?backup_id=` — téléchargement ;
//! - `POST /api/admin/restore` — restauration multipart ([`import`]) ;
//! - `POST /api/admin/sync-to-hub` / `POST /api/admin/sync-from-hub` ([`sync`]) ;
//! - `GET  /api/admin/backup/list` / `DELETE /api/admin/backup/{id}`.
//!
//! Format ZIP (`storage` = UPLOADS_DIR, owner `_system`, category `backups`) :
//! `data.json` = `{"metadata": {backup_id, app_slug, app_version, created_at,
//! created_by, format_version: "3.0", tables, extra_files, table_stats},
//! "data": {table: [rows]}}` + `files/<owner>/<category>/<filename>` +
//! `extra/<arcname>` ; ordre JSON préservé (serde_json `preserve_order`) ;
//! checksum = SHA-256 du ZIP.
//!
//! Markers `__type__` (formes LUES dans backup.py:138-151 et figées par les
//! tests) : datetime/date = isoformat, decimal = `str(Decimal)`,
//! bytes = base64 std — `{"__type__": <kind>, "value": <raw>}`.

pub mod estimate;
pub mod export;
pub mod import;
pub mod sync;

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Extension, Json, Router};
use base64::engine::general_purpose::STANDARD as B64_STD;
use base64::Engine;
use chrono::Timelike;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use sqlx::postgres::PgRow;
use sqlx::{Column, PgConnection, Row, TypeInfo};
use tracing::{error, info, warn};

use crate::auth::{require_role, RoleGuard, RoleLevel};
use crate::config::Config;
use crate::state::AppState;

// ---------------------------------------------------------------------------
// Constantes de parité (copiées du socle, verbatim)
// ---------------------------------------------------------------------------

/// Version du format coffre produit/consommé — parité `format_version "3.0"`.
pub const FORMAT_VERSION: &str = "3.0";

/// Taille moyenne estimée d'une ligne en JSON — parité `BYTES_PER_ROW_AVG`.
pub const BYTES_PER_ROW_AVG: u64 = 400;

/// Débit d'export estimé (10 MB/s) — parité `BYTES_PER_SECOND_ESTIMATE`.
pub const BYTES_PER_SECOND_ESTIMATE: u64 = 10 * 1024 * 1024;

/// Taille des batchs d'export streaming — parité `EXPORT_BATCH_SIZE`.
pub const EXPORT_BATCH_SIZE: usize = 1000;

/// Tables système exclues du backup — parité `EXCLUDED_TABLES`
/// (+ `schema_migrations` : registre des migrations du socle Rust,
/// équivalent fonctionnel d'`alembic_version` — restaurer ses lignes
/// d'un vieux backup corromprait l'état des migrations).
pub const EXCLUDED_TABLES: [&str; 3] = ["alembic_version", "spatial_ref_sys", "schema_migrations"];

// ---------------------------------------------------------------------------
// Utilitaires human (parité hub_socle/utils.py)
// ---------------------------------------------------------------------------

/// Format lisible d'une taille — parité `utils.human_readable_size`
/// (B/KB/MB/GB/TB/PB, une décimale, espace avant l'unité).
pub fn human_bytes(size: u64) -> String {
    let mut size = size as f64;
    for unit in ["B", "KB", "MB", "GB", "TB"] {
        if size < 1024.0 {
            return format!("{size:.1} {unit}");
        }
        size /= 1024.0;
    }
    format!("{size:.1} PB")
}

/// Format lisible d'une durée — parité `utils.human_readable_duration`
/// (« N sec » / « N min N sec » / « Nh N min »).
pub fn human_duration(seconds: f64) -> String {
    if seconds < 60.0 {
        format!("{seconds:.0} sec")
    } else if seconds < 3600.0 {
        let minutes = seconds / 60.0;
        let secs = seconds % 60.0;
        format!("{} min {} sec", minutes.floor(), secs as i64)
    } else {
        let hours = seconds / 3600.0;
        let minutes = (seconds % 3600.0) / 60.0;
        format!("{}h {} min", hours.floor(), minutes.floor())
    }
}

// ---------------------------------------------------------------------------
// Checksum + ZIP + storage (parité _compute_checksum / storage_manager)
// ---------------------------------------------------------------------------

/// Checksum SHA-256 (hex) des données — parité `_compute_checksum`.
pub fn compute_checksum(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

/// SHA-256 d'un fichier sur disque, par chunks — parité
/// `_compute_checksum_file` (RAM bornée à 1 Mo).
pub(crate) fn compute_checksum_file(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Extrait et parse `data.json` d'un ZIP de backup (JSON ordre préservé).
/// Erreurs sous forme de message (parité des messages 400 du restore).
pub fn zip_data_json(zip_bytes: &[u8]) -> Result<Value, String> {
    let reader = std::io::Cursor::new(zip_bytes);
    let mut archive = zip::ZipArchive::new(reader).map_err(|err| err.to_string())?;
    let mut file = archive
        .by_name("data.json")
        .map_err(|err| format!("Fichier de backup invalide: data.json manquant ({err})"))?;
    let mut content = String::new();
    file.read_to_string(&mut content)
        .map_err(|err| err.to_string())?;
    serde_json::from_str(&content)
        .map_err(|err| format!("Le fichier data.json est corrompu: {err}"))
}

/// Racine du storage — parité `StorageManager.base_path = UPLOADS_DIR`.
pub(crate) fn storage_root(cfg: &Config) -> PathBuf {
    PathBuf::from(&cfg.uploads_dir)
}

/// Dossier des backups locaux — parité `_system/backups` (owner `_system`,
/// category `backups` du storage_manager).
pub(crate) fn backups_dir(cfg: &Config) -> PathBuf {
    storage_root(cfg).join("_system").join("backups")
}

/// Chemin du ZIP d'un backup — parité `backup_<backup_id>.zip`.
pub(crate) fn backup_zip_path(cfg: &Config, backup_id: &str) -> Option<PathBuf> {
    // Défense traversée : le backup_id est un uuid4 du socle (tirets) ;
    // tout autre caractère (…, `/`, `\`, NUL) est refusé — équivalent
    // _sanitize_path du storage.
    if backup_id.is_empty()
        || !backup_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        return None;
    }
    Some(backups_dir(cfg).join(format!("backup_{backup_id}.zip")))
}

/// Identifiant SQL sûr — parité `_SAFE_IDENTIFIER_RE`
/// (`^[a-zA-Z_][a-zA-Z0-9_]*$`).
pub(crate) fn is_safe_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

// ---------------------------------------------------------------------------
// Découverte schéma (parité _get_all_tables / _get_table_columns /
// _get_primary_key_columns / _get_fk_dependencies / _topological_table_order)
// ---------------------------------------------------------------------------

/// Toutes les tables du schéma public, hors tables système, identifiants
/// sûrs uniquement — parité `_get_all_tables` (ordre alphabétique).
pub(crate) async fn get_all_tables(conn: &mut PgConnection) -> Result<Vec<String>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT table_name FROM information_schema.tables \
         WHERE table_schema = 'public' AND table_type = 'BASE TABLE' \
         ORDER BY table_name",
    )
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| row.get::<String, _>(0))
        .filter(|t| !EXCLUDED_TABLES.contains(&t.as_str()) && is_safe_identifier(t))
        .collect())
}

/// Colonne existante : nom + type information_schema (data_type pilote le
/// bind dynamique du restore et les casts d'export).
#[derive(Debug, Clone)]
pub(crate) struct ColumnInfo {
    pub name: String,
    /// information_schema.columns.data_type ("integer", "jsonb", …)
    pub data_type: String,
}

/// Colonnes d'une table (ordre physique) — parité `_get_table_columns`.
pub(crate) async fn get_table_columns(
    conn: &mut PgConnection,
    table: &str,
) -> Result<Vec<ColumnInfo>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT column_name, data_type FROM information_schema.columns \
         WHERE table_schema = 'public' AND table_name = $1 ORDER BY ordinal_position",
    )
    .bind(table)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| ColumnInfo {
            name: row.get(0),
            data_type: row.get(1),
        })
        .collect())
}

/// Colonnes de la clé primaire (ordre de définition) — parité
/// `_get_primary_key_columns`.
pub(crate) async fn get_primary_key_columns(
    conn: &mut PgConnection,
    table: &str,
) -> Result<Vec<String>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT a.attname FROM pg_index i \
         CROSS JOIN LATERAL unnest(i.indkey) WITH ORDINALITY AS k(attnum, ord) \
         JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = k.attnum \
         WHERE i.indrelid = $1::regclass AND i.indisprimary ORDER BY k.ord",
    )
    .bind(table)
    .fetch_all(conn)
    .await?;
    Ok(rows.into_iter().map(|row| row.get(0)).collect())
}

/// Compte les lignes d'une table — parité `_get_table_row_count`.
pub(crate) async fn table_row_count(
    conn: &mut PgConnection,
    table: &str,
) -> Result<i64, sqlx::Error> {
    let row = sqlx::query(&format!("SELECT COUNT(*) FROM \"{table}\""))
        .fetch_one(conn)
        .await?;
    Ok(row.get::<i64, _>(0))
}

/// Dépendances FK du schéma public : {table → {tables référencées}},
/// auto-références exclues — parité `_get_fk_dependencies` (query verbatim).
pub(crate) async fn get_fk_dependencies(
    conn: &mut PgConnection,
) -> Result<HashMap<String, HashSet<String>>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT tc.table_name, ccu.table_name AS referenced_table \
         FROM information_schema.table_constraints tc \
         JOIN information_schema.key_column_usage kcu \
           ON tc.constraint_name = kcu.constraint_name AND tc.table_schema = kcu.table_schema \
         JOIN information_schema.constraint_column_usage ccu \
           ON tc.constraint_name = ccu.constraint_name AND tc.table_schema = ccu.table_schema \
         WHERE tc.constraint_type = 'FOREIGN KEY' AND tc.table_schema = 'public'",
    )
    .fetch_all(conn)
    .await?;
    let mut deps: HashMap<String, HashSet<String>> = HashMap::new();
    for row in rows {
        let table: String = row.get(0);
        let referenced: String = row.get(1);
        if referenced != table {
            deps.entry(table).or_default().insert(referenced);
        }
    }
    Ok(deps)
}

/// Ordre d'import respectant les FK (Kahn, tie-break alphabétique) — parité
/// `_topological_table_order`. Les cycles (non résolubles par l'ordre) sont
/// ajoutés à la fin, isolés par les savepoints de la boucle d'import.
pub(crate) fn topological_table_order(
    table_names: &[String],
    fk_deps: &HashMap<String, HashSet<String>>,
) -> Vec<String> {
    let names: HashSet<&String> = table_names.iter().collect();
    // BTreeMap : l'itération est déjà triée (tie-break alphabétique).
    let mut remaining: std::collections::BTreeMap<String, HashSet<String>> = table_names
        .iter()
        .map(|t| {
            let deps = fk_deps
                .get(t)
                .map(|ds| ds.iter().filter(|d| names.contains(d)).cloned().collect())
                .unwrap_or_default();
            (t.clone(), deps)
        })
        .collect();
    let mut ordered = Vec::with_capacity(table_names.len());
    let mut done: HashSet<String> = HashSet::new();
    while !remaining.is_empty() {
        let ready: Vec<String> = remaining
            .iter()
            .filter(|(_, ds)| ds.iter().all(|d| done.contains(d)))
            .map(|(t, _)| t.clone())
            .collect();
        if ready.is_empty() {
            // Cycles restants : ajoutés triés, isolés par savepoints à l'import.
            ordered.extend(remaining.into_keys());
            break;
        }
        for t in ready {
            done.insert(t.clone());
            remaining.remove(&t);
            ordered.push(t);
        }
    }
    ordered
}

// ---------------------------------------------------------------------------
// Markers __type__ — formes LUES dans backup.py:138-151, FIGÉES par les tests
// ---------------------------------------------------------------------------

/// `{"__type__": kind, "value": raw}` — forme exacte `_serialize_value`.
fn type_marker(kind: &str, value: Value) -> Value {
    let mut map = Map::new();
    map.insert("__type__".to_string(), Value::String(kind.to_string()));
    map.insert("value".to_string(), value);
    Value::Object(map)
}

/// isoformat d'un datetime naïf — parité `datetime.isoformat()`
/// (microsecondes à 6 chiffres seulement si non nul, jamais de millièmes).
pub(crate) fn isoformat_naive(ndt: chrono::NaiveDateTime) -> String {
    let micros = ndt.nanosecond() / 1_000;
    if micros == 0 {
        ndt.format("%Y-%m-%dT%H:%M:%S").to_string()
    } else {
        ndt.format("%Y-%m-%dT%H:%M:%S%.6f").to_string()
    }
}

/// isoformat d'un datetime UTC — parité `datetime.isoformat()` asyncpg
/// (offset « +00:00 », microsecondes seulement si non nul).
pub(crate) fn isoformat_utc(dt: chrono::DateTime<chrono::Utc>) -> String {
    let micros = dt.nanosecond() / 1_000;
    if micros == 0 {
        dt.format("%Y-%m-%dT%H:%M:%S+00:00").to_string()
    } else {
        dt.format("%Y-%m-%dT%H:%M:%S%.6f+00:00").to_string()
    }
}

/// Sérialise une valeur PG en JSON avec markers `__type__` — parité
/// `_serialize_value` : datetime/date/Decimal/bytes marqués, le reste
/// passe tel quel (JSON natif).
///
/// `numeric_text` : la colonne a été CASTée en text par le SELECT d'export
/// (fix I2 — NUMERIC indécodable par rust_decimal : NaN, précision > 96-bit
/// mantisse ; le texte PostgreSQL est fidèle à `str(Decimal)` Python) →
/// marker decimal direct depuis la chaîne.
pub(crate) fn serialize_value(row: &PgRow, index: usize, numeric_text: bool) -> Value {
    let type_name = row.columns()[index].type_info().name().to_string();
    if numeric_text {
        // Colonne NUMERIC exportée en texte (fix I2) — marker decimal
        // fidèle, identique à `{"__type__": "decimal", "value": str(Decimal)}`
        // du socle (backup.py:144-146) : PG text ≡ str(Decimal(asyncpg)).
        return match row.try_get_unchecked::<String, _>(index) {
            Ok(text) => {
                // Visibilité (parité du warn! des tableaux) : valeur hors
                // périmètre Decimal standard (NaN/Infinity/précision élevée).
                let non_standard = text.len() > 31
                    || text
                        .chars()
                        .any(|c| !(c.is_ascii_digit() || c == '.' || c == '-' || c == '+'));
                if non_standard {
                    warn!("⚠️ NUMERIC hors Decimal standard — exporté texte fidèle: {text}");
                }
                type_marker("decimal", Value::String(text))
            }
            Err(_) => Value::Null,
        };
    }
    match type_name.as_str() {
        "BOOL" => row
            .try_get_unchecked::<bool, _>(index)
            .map(Value::Bool)
            .unwrap_or(Value::Null),
        "INT2" | "INT4" | "INT8" | "OID" => row
            .try_get_unchecked::<i64, _>(index)
            .map(Value::from)
            .unwrap_or(Value::Null),
        "FLOAT4" | "FLOAT8" => row
            .try_get_unchecked::<f64, _>(index)
            .map(Value::from)
            .unwrap_or(Value::Null),
        // Parité Python : bytes → {"__type__": "bytes", "value": b64 std}.
        "BYTEA" => match row.try_get_unchecked::<Vec<u8>, _>(index) {
            Ok(bytes) => type_marker("bytes", Value::String(B64_STD.encode(bytes))),
            Err(_) => Value::Null,
        },
        // Parité asyncpg : json/jsonb décodés en str (chaîne JSON brute),
        // réinjectée telle quelle à l'import (codec jsonb asyncpg).
        // Décodage via serde_json::Value : le decode String brut inclurait
        // l'octet de version du format binaire jsonb.
        "JSON" | "JSONB" => match row.try_get_unchecked::<Value, _>(index) {
            Ok(value) => Value::String(value.to_string()),
            Err(_) => Value::Null,
        },
        // Parité Python : datetime naïf → isoformat sans offset.
        "TIMESTAMP" => match row.try_get_unchecked::<chrono::NaiveDateTime, _>(index) {
            Ok(ndt) => type_marker("datetime", Value::String(isoformat_naive(ndt))),
            Err(_) => Value::Null,
        },
        // Parité Python : datetime tz-aware UTC → isoformat +00:00.
        "TIMESTAMPTZ" => match row.try_get_unchecked::<chrono::DateTime<chrono::Utc>, _>(index) {
            Ok(dt) => type_marker("datetime", Value::String(isoformat_utc(dt))),
            Err(_) => Value::Null,
        },
        // Parité Python : date → isoformat court.
        "DATE" => match row.try_get_unchecked::<chrono::NaiveDate, _>(index) {
            Ok(date) => type_marker("date", Value::String(date.to_string())),
            Err(_) => Value::Null,
        },
        // UUID : chaîne simple (le socle ne marker pas les UUID — asyncpg les
        // renvoie en uuid.UUID, sérialisé tel quel côté Rust).
        "UUID" => row
            .try_get_unchecked::<sqlx::types::Uuid, _>(index)
            .map(|u| Value::String(u.to_string()))
            .unwrap_or(Value::Null),
        // Tableaux PG : listes JSON (asyncpg renvoie des listes Python).
        name if name.starts_with('_') => serialize_array(row, index),
        // Texte (TEXT/VARCHAR/CHAR/NAME/CITEXT/…) et fallback scalaires.
        _ => row
            .try_get_unchecked::<String, _>(index)
            .map(Value::String)
            .unwrap_or_else(|_| {
                row.try_get_unchecked::<Value, _>(index)
                    .unwrap_or(Value::Null)
            }),
    }
}

/// Sérialise une cellule tableau PG en liste JSON (tentatives typées).
fn serialize_array(row: &PgRow, index: usize) -> Value {
    macro_rules! try_vec {
        ($t:ty) => {
            if let Ok(values) = row.try_get_unchecked::<Vec<$t>, _>(index) {
                return Value::from(values.into_iter().map(Value::from).collect::<Vec<_>>());
            }
        };
    }
    try_vec!(String);
    try_vec!(i64);
    try_vec!(f64);
    try_vec!(bool);
    warn!(
        "⚠️ Type tableau PG non supporté à l'export — null (colonne {})",
        row.columns()[index].name()
    );
    Value::Null
}

/// Sérialise une ligne entière en objet JSON ordre des colonnes préservé.
/// `numeric_text` : noms des colonnes NUMERIC exportées en texte (fix I2).
pub(crate) fn serialize_row(row: &PgRow, numeric_text: &HashSet<String>) -> Value {
    let mut map = Map::new();
    for (index, column) in row.columns().iter().enumerate() {
        let is_numeric_text = numeric_text.contains(column.name());
        map.insert(
            column.name().to_string(),
            serialize_value(row, index, is_numeric_text),
        );
    }
    Value::Object(map)
}

// ---------------------------------------------------------------------------
// CellValue — valeur typée pour bind dynamique à l'import (restore)
// ---------------------------------------------------------------------------

/// Valeur décodée d'un marker/valeur JSON, prête à être bindée en paramètre
/// sqlx. Équivalent typé de `_deserialize_value` + `_normalize_db_value` +
/// les coercions asyncpg (str → enum/jsonb via introspection du statement).
/// Le bind passe par [`bind_cell`] (match par variante) : sqlx requiert un
/// `Type` statique, impossible pour une valeur dont l'OID varie à l'exécution.
#[derive(Debug, Clone)]
pub(crate) enum CellValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Decimal(rust_decimal::Decimal),
    /// NUMERIC hors périmètre rust_decimal (précision > 96-bit mantisse) —
    /// décodage/encodage binaire exact via bigdecimal (fix I2). NB : le
    /// décodage binaire sqlx aligne l'échelle sur un multiple de 4 → jusqu'à
    /// 3 zeros de fin possibles sur colonne numeric NON typée (valeur
    /// numériquement identique) ; les colonnes typées reprennent leur typmod.
    BigNumeric(bigdecimal::BigDecimal),
    Timestamp(chrono::DateTime<chrono::Utc>),
    Date(chrono::NaiveDate),
    Bytes(Vec<u8>),
    Uuid(sqlx::types::Uuid),
    Json(Value),
}

/// Bind une cellule dans une requête sqlx — l'OID du paramètre suit la
/// variante ET la colonne cible (Postgres applique les casts d'affectation
/// vers le type de la colonne : int8→int4/int2/numeric, float8→numeric…).
/// NULL : bindé dans le type de la colonne cible (un NULL texte vers une
/// colonne entière échouerait à la résolution de type).
///
/// fix I1 : `Timestamp` bindé **naïf** (`naive_utc()`) vers
/// `timestamp without time zone` — le paramètre timestamptz serait casté
/// par PG via le GUC `TimeZone` de la session (décalage silencieux si le
/// serveur n'est pas UTC) ; asyncpg/Python préserve le littéral naïf.
pub(crate) fn bind_cell<'q>(
    query: sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments>,
    cell: &CellValue,
    target: &ColumnInfo,
) -> sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments> {
    match cell {
        CellValue::Null => match target.data_type.as_str() {
            "boolean" => query.bind(None::<bool>),
            "smallint" | "integer" | "bigint" => query.bind(None::<i64>),
            "real" | "double precision" => query.bind(None::<f64>),
            "numeric" | "decimal" => query.bind(None::<rust_decimal::Decimal>),
            "timestamp without time zone" => query.bind(None::<chrono::NaiveDateTime>),
            "timestamp with time zone" => query.bind(None::<chrono::DateTime<chrono::Utc>>),
            "date" => query.bind(None::<chrono::NaiveDate>),
            "bytea" => query.bind(None::<Vec<u8>>),
            "uuid" => query.bind(None::<sqlx::types::Uuid>),
            "json" | "jsonb" => query.bind(None::<serde_json::Value>),
            _ => query.bind(None::<String>),
        },
        CellValue::Bool(value) => query.bind(*value),
        CellValue::Int(value) => query.bind(*value),
        CellValue::Float(value) => query.bind(*value),
        CellValue::Str(value) => query.bind(value.clone()),
        CellValue::Decimal(value) => query.bind(*value),
        CellValue::BigNumeric(value) => query.bind(value.clone()),
        CellValue::Timestamp(value) => match target.data_type.as_str() {
            // fix I1 : OID timestamp naïf — aucun GUC TimeZone en jeu.
            "timestamp without time zone" => query.bind(value.naive_utc()),
            _ => query.bind(*value),
        },
        CellValue::Date(value) => query.bind(*value),
        CellValue::Bytes(value) => query.bind(value.clone()),
        CellValue::Uuid(value) => query.bind(*value),
        CellValue::Json(value) => query.bind(value.clone()),
    }
}

/// Expression SQL du placeholder pour une cellule — parité du reste du
/// generateur (fix I2) : une valeur texte NUMERIC non représentable par
/// Decimal (NaN/Infinity — BigDecimal ne les porte pas) passe par un CAST
/// explicite `$n::numeric` (conversion I/O PG : accepte `'NaN'`, `'Infinity'`,
/// toute précision), là où un paramètre typé TEXT serait refusé à la
/// résolution de type.
pub(crate) fn placeholder_expr(index: usize, cell: &CellValue, target: &ColumnInfo) -> String {
    match (cell, target.data_type.as_str()) {
        (CellValue::Str(_), "numeric" | "decimal") => format!("CAST(${index} AS numeric)"),
        _ => format!("${index}"),
    }
}

/// Parse un marker datetime (isoformat naïf ou offset) en DateTime<Utc>.
fn parse_datetime_marker(raw: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    use chrono::{NaiveDate, NaiveDateTime, TimeZone, Utc};
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(raw) {
        return Some(dt.with_timezone(&Utc));
    }
    // Formats isoformat sans offset (TIMESTAMP sans tz) et avec espace.
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S%.f",
    ] {
        if let Ok(ndt) = NaiveDateTime::parse_from_str(raw, fmt) {
            return Some(Utc.from_utc_datetime(&ndt));
        }
    }
    // Date seule (isoformat date injecté dans une colonne timestamp).
    if let Ok(date) = NaiveDate::parse_from_str(raw, "%Y-%m-%d") {
        return date
            .and_hms_opt(0, 0, 0)
            .map(|ndt| Utc.from_utc_datetime(&ndt));
    }
    None
}

/// Valeur JSON (éventuellement marker `__type__`) → [`CellValue`] pour le
/// bind vers une colonne de type `target` — fusion de `_deserialize_value`
/// (décodage markers) et `_normalize_db_value` (jsonb/objets composites).
pub(crate) fn value_to_cell(value: &Value, target: &ColumnInfo) -> CellValue {
    match value {
        Value::Null => CellValue::Null,
        Value::Bool(b) => CellValue::Bool(*b),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                CellValue::Int(i)
            } else if let Some(f) = n.as_f64() {
                CellValue::Float(f)
            } else {
                CellValue::Str(n.to_string())
            }
        }
        Value::String(s) => {
            // Parité asyncpg : une str pour un jsonb est un document JSON
            // (le codec parse) ; pour les autres types, str brute.
            match target.data_type.as_str() {
                "json" | "jsonb" => match serde_json::from_str::<Value>(s) {
                    Ok(parsed) => CellValue::Json(parsed),
                    Err(_) => CellValue::Json(Value::String(s.clone())),
                },
                "uuid" => match sqlx::types::Uuid::parse_str(s) {
                    Ok(uuid) => CellValue::Uuid(uuid),
                    Err(_) => CellValue::Str(s.clone()),
                },
                "bytea" => CellValue::Bytes(s.clone().into_bytes()),
                _ => CellValue::Str(s.clone()),
            }
        }
        Value::Object(obj) => {
            let marker_kind = obj.get("__type__").and_then(Value::as_str);
            let raw = obj.get("value").cloned().unwrap_or(Value::Null);
            match (marker_kind, raw.as_str()) {
                // Markers __type__ — formes exactes du socle (backup.py:157-178).
                (Some("datetime"), Some(raw_str)) => match parse_datetime_marker(raw_str) {
                    Some(dt) => CellValue::Timestamp(dt),
                    None => CellValue::Str(raw_str.to_string()),
                },
                (Some("date"), Some(raw_str)) => {
                    match chrono::NaiveDate::parse_from_str(raw_str, "%Y-%m-%d") {
                        Ok(date) => CellValue::Date(date),
                        Err(_) => CellValue::Str(raw_str.to_string()),
                    }
                }
                (Some("decimal"), Some(raw_str)) => {
                    // fix I2 : rust_decimal (≤ 96-bit mantisse) → bigdecimal
                    // (précision arbitraire) → texte brut (NaN/Infinity :
                    // bindé via CAST($n AS numeric), cf. placeholder_expr).
                    match rust_decimal::Decimal::from_str_exact(raw_str) {
                        Ok(decimal) => CellValue::Decimal(decimal),
                        Err(_) => match raw_str.parse::<bigdecimal::BigDecimal>() {
                            Ok(numeric) => CellValue::BigNumeric(numeric),
                            Err(_) => CellValue::Str(raw_str.to_string()),
                        },
                    }
                }
                (Some("bytes"), Some(raw_str)) => {
                    // Parité : base64 corrompu → valeur brute conservée.
                    match B64_STD.decode(raw_str.as_bytes()) {
                        Ok(bytes) => CellValue::Bytes(bytes),
                        Err(_) => CellValue::Str(raw_str.to_string()),
                    }
                }
                // Dict sans marker (ou marker inconnu) → _normalize_db_value :
                // sérialisé en chaîne JSON sauf vers une colonne json/jsonb.
                _ => match target.data_type.as_str() {
                    "json" | "jsonb" => CellValue::Json(value.clone()),
                    _ => CellValue::Str(value.to_string()),
                },
            }
        }
        Value::Array(_) => match target.data_type.as_str() {
            "json" | "jsonb" => CellValue::Json(value.clone()),
            _ => CellValue::Str(value.to_string()),
        },
    }
}

// ---------------------------------------------------------------------------
// Savepoints (parité begin_nested — sqlx n'expose pas de nested transaction)
// ---------------------------------------------------------------------------

/// SAVEPOINT nommé sur la connexion courante — fonctions libres (pas de
/// garde détenant l'emprunt : plusieurs requêtes s'intercalent entre
/// SAVEPOINT et RELEASE/ROLLBACK sur la même transaction).
pub(crate) async fn savepoint_begin(
    conn: &mut PgConnection,
    name: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(&format!("SAVEPOINT {name}"))
        .execute(&mut *conn)
        .await
        .map(|_| ())
}

pub(crate) async fn savepoint_release(
    conn: &mut PgConnection,
    name: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(&format!("RELEASE SAVEPOINT {name}"))
        .execute(&mut *conn)
        .await
        .map(|_| ())
}

pub(crate) async fn savepoint_rollback(
    conn: &mut PgConnection,
    name: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(&format!("ROLLBACK TO SAVEPOINT {name}"))
        .execute(&mut *conn)
        .await
        .map(|_| ())
}

/// Compteur de savepoints (noms uniques `sp_<n>` sur une transaction).
#[derive(Default)]
pub(crate) struct SavepointCounter(u32);

impl SavepointCounter {
    pub fn next_name(&mut self) -> String {
        self.0 += 1;
        format!("sp_{}", self.0)
    }
}

// ---------------------------------------------------------------------------
// Routeur — 8 endpoints gated require_role(ADMIN)
// ---------------------------------------------------------------------------

/// Routeur backup — à monter DANS `create_router` entre core et extra
/// (parité create_app:244-255).
pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route(
            "/api/admin/backup/estimate",
            get(estimate_handler).route_layer(Extension(require_role(RoleLevel::ADMIN))),
        )
        .route(
            "/api/admin/backup",
            post(create_backup_handler).route_layer(Extension(require_role(RoleLevel::ADMIN))),
        )
        .route(
            "/api/admin/backup/download",
            get(download_handler).route_layer(Extension(require_role(RoleLevel::ADMIN))),
        )
        .route(
            "/api/admin/restore",
            post(restore_handler).route_layer(Extension(require_role(RoleLevel::ADMIN))),
        )
        .route(
            "/api/admin/sync-to-hub",
            post(sync::sync_to_hub).route_layer(Extension(require_role(RoleLevel::ADMIN))),
        )
        .route(
            "/api/admin/sync-from-hub",
            post(sync::sync_from_hub).route_layer(Extension(require_role(RoleLevel::ADMIN))),
        )
        .route(
            "/api/admin/backup/list",
            get(list_handler).route_layer(Extension(require_role(RoleLevel::ADMIN))),
        )
        .route(
            "/api/admin/backup/{backup_id}",
            delete(delete_handler).route_layer(Extension(require_role(RoleLevel::ADMIN))),
        )
        // Parité FastAPI : aucune limite de taille de corps (le ZIP du restore
        // dépasse la limite axum par défaut de 2 Mo).
        .layer(DefaultBodyLimit::disable())
        .with_state(state)
}

// ---------------------------------------------------------------------------
// Handlers de ce fichier (estimate/export/import/sync vivent en sous-modules)
// ---------------------------------------------------------------------------

async fn estimate_handler(State(state): State<Arc<AppState>>, _guard: RoleGuard) -> Response {
    match estimate::estimate_backup(&state).await {
        Ok(value) => Json(value).into_response(),
        Err(err) => {
            error!("❌ Erreur estimation backup: {err}");
            detail_response(StatusCode::INTERNAL_SERVER_ERROR, err)
        }
    }
}

async fn create_backup_handler(State(state): State<Arc<AppState>>, guard: RoleGuard) -> Response {
    match export::create_backup(&state, &guard.payload().sub).await {
        Ok(value) => Json(value).into_response(),
        Err(err) => {
            error!("❌ Erreur création backup: {err}");
            detail_response(StatusCode::INTERNAL_SERVER_ERROR, err)
        }
    }
}

async fn download_handler(
    State(state): State<Arc<AppState>>,
    _guard: RoleGuard,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let Some(backup_id) = params.get("backup_id") else {
        return detail_response(StatusCode::BAD_REQUEST, "Paramètre backup_id requis");
    };
    let Some(path) = backup_zip_path(&state.cfg, backup_id) else {
        return detail_response(StatusCode::NOT_FOUND, "Backup non trouvé");
    };
    if !path.is_file() {
        return detail_response(StatusCode::NOT_FOUND, "Backup non trouvé");
    }
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) => {
            error!("❌ Lecture backup {backup_id} impossible: {err}");
            return detail_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Lecture du backup impossible",
            );
        }
    };
    info!("📥 Téléchargement backup {backup_id}");
    let filename = format!("{}_backup_{backup_id}.zip", state.cfg.app_slug);
    (
        [
            (header::CONTENT_TYPE, "application/zip"),
            (
                header::CONTENT_DISPOSITION,
                Box::leak(format!("attachment; filename=\"{filename}\"").into_boxed_str()) as &str,
            ),
        ],
        bytes,
    )
        .into_response()
}

async fn restore_handler(
    State(state): State<Arc<AppState>>,
    guard: RoleGuard,
    multipart: axum::extract::Multipart,
) -> Response {
    match import::restore_backup(&state, &guard.payload().sub, multipart).await {
        Ok(value) => Json(value).into_response(),
        Err(RestoreError::BadRequest(detail)) => detail_response(StatusCode::BAD_REQUEST, detail),
        Err(RestoreError::Internal(detail)) => {
            error!("❌ Erreur restauration: {detail}");
            detail_response(StatusCode::INTERNAL_SERVER_ERROR, detail)
        }
    }
}

async fn list_handler(State(state): State<Arc<AppState>>, _guard: RoleGuard) -> Response {
    Json(list_backups(&state)).into_response()
}

async fn delete_handler(
    State(state): State<Arc<AppState>>,
    _guard: RoleGuard,
    axum::extract::Path(backup_id): axum::extract::Path<String>,
) -> Response {
    let Some(path) = backup_zip_path(&state.cfg, &backup_id) else {
        return detail_response(StatusCode::NOT_FOUND, "Backup non trouvé");
    };
    if std::fs::remove_file(&path).is_ok() {
        info!("🗑️ Backup {backup_id} supprimé");
        Json(message_response(
            "Backup supprimé",
            Some(format!("ID: {backup_id}")),
        ))
        .into_response()
    } else {
        detail_response(StatusCode::NOT_FOUND, "Backup non trouvé")
    }
}

// ---------------------------------------------------------------------------
// Erreurs + helpers réponses
// ---------------------------------------------------------------------------

/// Erreur du restore : 400 (ZIP/data.json invalide) vs 500 (interne) — parité
/// HTTPException BadZipFile/JSONDecodeError vs Exception générique.
#[derive(Debug)]
pub(crate) enum RestoreError {
    BadRequest(String),
    Internal(String),
}

impl std::fmt::Display for RestoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RestoreError::BadRequest(detail) => write!(f, "{detail}"),
            RestoreError::Internal(detail) => write!(f, "{detail}"),
        }
    }
}

fn detail_response(status: StatusCode, detail: impl Into<String>) -> Response {
    (status, Json(json!({ "detail": detail.into() }))).into_response()
}

/// Shape `MessageResponse` (schemas_core.py:90-93).
fn message_response(message: &str, detail: Option<String>) -> Value {
    let mut map = Map::new();
    map.insert("message".to_string(), Value::String(message.to_string()));
    map.insert(
        "detail".to_string(),
        detail.map(Value::String).unwrap_or(Value::Null),
    );
    Value::Object(map)
}

// ---------------------------------------------------------------------------
// Liste des backups locaux (parité list_local_backups, backup.py:1394+)
// ---------------------------------------------------------------------------

/// Liste les backups stockés localement, triés par created_at desc. Les
/// métadonnées sont relues dans le data.json de chaque ZIP (parité).
pub(crate) fn list_backups(state: &AppState) -> Value {
    let mut backups: Vec<Map<String, Value>> = Vec::new();
    let dir = backups_dir(&state.cfg);
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(_) => return Value::Array(Vec::new()),
    };
    for entry in entries.flatten() {
        let filename = entry.file_name().to_string_lossy().to_string();
        if !(filename.starts_with("backup_") && filename.ends_with(".zip")) {
            continue;
        }
        let backup_id = filename
            .strip_prefix("backup_")
            .and_then(|f| f.strip_suffix(".zip"))
            .unwrap_or(&filename)
            .to_string();
        let Ok(bytes) = std::fs::read(entry.path()) else {
            continue;
        };
        // Métadonnées par défaut (= comportement dégradé si ZIP illisible).
        let mut created_at = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .map(|t| {
                chrono::DateTime::<chrono::Utc>::from(t)
                    .to_rfc3339_opts(chrono::SecondsFormat::Micros, false)
            })
            .unwrap_or_default();
        let mut created_by = "unknown".to_string();
        let mut includes_files = false;
        let mut total_files = 0i64;
        let mut table_stats: Map<String, Value> = Map::new();
        let checksum = compute_checksum(&bytes);

        if let Ok(mut archive) = zip::ZipArchive::new(std::io::Cursor::new(&bytes)) {
            let file_entries: Vec<String> = archive
                .file_names()
                .filter(|n| n.starts_with("files/") && !n.ends_with('/'))
                .map(str::to_string)
                .collect();
            includes_files = !file_entries.is_empty();
            total_files = file_entries.len() as i64;
            if let Ok(mut file) = archive.by_name("data.json") {
                let mut content = String::new();
                if file.read_to_string(&mut content).is_ok() {
                    if let Ok(data_json) = serde_json::from_str::<Value>(&content) {
                        let metadata = data_json.get("metadata").cloned().unwrap_or_default();
                        created_by = metadata
                            .get("created_by")
                            .and_then(Value::as_str)
                            .unwrap_or(&created_by)
                            .to_string();
                        if let Some(at) = metadata.get("created_at").and_then(Value::as_str) {
                            created_at = at.to_string();
                        }
                        if let Some(stats) = metadata.get("table_stats").and_then(Value::as_object)
                        {
                            table_stats = stats.clone();
                        }
                    }
                }
            }
        }

        let size = bytes.len() as i64;
        // Shape BackupMetadata (schemas_core.py:193-209) — ordre pydantic.
        let mut item = Map::new();
        item.insert("backup_id".to_string(), Value::String(backup_id));
        item.insert(
            "app_slug".to_string(),
            Value::String(state.cfg.app_slug.clone()),
        );
        item.insert(
            "app_version".to_string(),
            Value::String(state.cfg.app_version()),
        );
        item.insert("created_at".to_string(), Value::String(created_at));
        item.insert("created_by".to_string(), Value::String(created_by));
        item.insert(
            "total_items".to_string(),
            table_stats.get("items").cloned().unwrap_or(Value::from(0)),
        );
        item.insert(
            "total_preferences".to_string(),
            table_stats
                .get("user_preferences")
                .cloned()
                .unwrap_or(Value::from(0)),
        );
        item.insert("total_files".to_string(), Value::from(total_files));
        item.insert(
            "total_test_data".to_string(),
            table_stats
                .get("test_data")
                .cloned()
                .unwrap_or(Value::from(0)),
        );
        item.insert("total_size_bytes".to_string(), Value::from(size));
        item.insert(
            "total_size_human".to_string(),
            Value::String(human_bytes(size as u64)),
        );
        item.insert("includes_files".to_string(), Value::Bool(includes_files));
        item.insert("checksum".to_string(), Value::String(checksum));
        backups.push(item);
    }

    // Plus récent d'abord (ISO 8601 : ordre lexicographique = chronologique).
    backups.sort_by(|a, b| {
        let at = |m: &Map<String, Value>| {
            m.get("created_at")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        at(b).cmp(&at(a))
    });
    Value::Array(backups.into_iter().map(Value::Object).collect())
}
