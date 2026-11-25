// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

//! Base de données PostgreSQL — pool sqlx + runner de migrations SQL.
//!
//! Parité stricte avec `hub_socle/database.py` (runner custom, PAS la feature
//! `migrate` sqlx — noms de fichiers/versions et sémantique de reprise
//! différents) :
//! - pool : `max_connections=15` (≈ pool_size 5 + max_overflow 10),
//!   `acquire_timeout=30 s`, `idle_timeout=1800 s` (parité pool_recycle),
//!   `test_before_acquire=true` (parité pool_pre_ping) ;
//! - migrations : dossiers FUSIONNÉS triés par nom de fichier (crate
//!   `migrations/` socle 090+ coexiste avec l'app `/app/migrations`),
//!   table `schema_migrations(version, filename, applied_at)`, split des
//!   statements dollar-quote-aware, strip des commentaires `--` string-aware,
//!   transaction par lot + SAVEPOINT par statement, migration marquée
//!   appliquée SEULEMENT si TOUS ses statements passent (sinon re-jouée au
//!   prochain boot — les migrations doivent être idempotentes).

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;

use sqlx::postgres::{PgPool, PgPoolOptions};
use sqlx::{Connection, Transaction};
use tracing::{error, info, warn};

use crate::config::Config;

// ---------------------------------------------------------------------------
// Erreurs
// ---------------------------------------------------------------------------

#[derive(Debug, thiserror::Error)]
pub enum DatabaseError {
    #[error("connexion PostgreSQL : {0}")]
    Connect(String),
    #[error("E/S migrations : {0}")]
    Io(String),
    #[error("migrations : {0}")]
    Migration(String),
}

/// Alias de résultat du module.
pub type Result<T> = std::result::Result<T, DatabaseError>;

// ---------------------------------------------------------------------------
// Pool — parité create_async_engine(pool_size=5, max_overflow=10, …)
// ---------------------------------------------------------------------------

/// Pool PostgreSQL applicatif. Parité `database.py:26-34` : pool_size 5 +
/// max_overflow 10 → 15 connexions max, timeout d'emprunt 30 s, recyclage
/// des connexions 30 min, vérification à l'emprunt.
pub async fn connect(cfg: &Config) -> Result<PgPool> {
    PgPoolOptions::new()
        .max_connections(15)
        .acquire_timeout(Duration::from_secs(30))
        .idle_timeout(Duration::from_secs(1800))
        .test_before_acquire(true)
        .connect(&cfg.database_url())
        .await
        .map_err(|err| DatabaseError::Connect(err.to_string()))
}

/// Pool paresseux : mêmes options, AUCUNE connexion vérifiée à la
/// construction (équivalent du `create_async_engine` SQLAlchemy, paresseux
/// par défaut — la première requête déclenche la connexion, le boot
/// n'attend jamais la base). Utilisé par `state::AppState::build` en
/// best-effort.
pub fn connect_lazy(cfg: &Config) -> PgPool {
    let options: sqlx::postgres::PgConnectOptions =
        cfg.database_url().parse().expect("URL PostgreSQL invalide");
    PgPoolOptions::new()
        .max_connections(15)
        .acquire_timeout(Duration::from_secs(30))
        .idle_timeout(Duration::from_secs(1800))
        .test_before_acquire(true)
        .connect_lazy_with(options)
}

// ---------------------------------------------------------------------------
// SQL — strip commentaires + split statements (ports verbatim du socle)
// ---------------------------------------------------------------------------

/// Retire les commentaires SQL (`--`) d'un bloc : lignes entières ET fins de
/// ligne, en ignorant les occurrences de `--` placées dans une chaîne quotée
/// (`'…'` avec échappement `''`).
///
/// Doit être appelé AVANT [`split_sql_statements`] : une apostrophe dans un
/// commentaire (« d'ingestion ») ouvrirait sinon une chaîne fantôme dans le
/// splitter, qui avalerait tous les `;` suivants et fusionnerait la migration
/// entière en un statement → échec systématique, migration jamais appliquée
/// (bug 2.30.2 : fresh-install bloquée, ex. une app fine, migrations 003/006). Parité
/// `database.py::_strip_sql_comments`.
pub fn strip_sql_comments(sql_block: &str) -> String {
    let mut cleaned_lines: Vec<String> = Vec::new();
    for line in sql_block.lines() {
        let chars: Vec<char> = line.chars().collect();
        let mut out = String::new();
        let mut in_string = false;
        let mut i = 0;
        while i < chars.len() {
            let ch = chars[i];
            if in_string {
                out.push(ch);
                if ch == '\'' {
                    if i + 1 < chars.len() && chars[i + 1] == '\'' {
                        out.push('\''); // '' échappé → un seul quote
                        i += 1;
                    } else {
                        in_string = false;
                    }
                }
            } else if ch == '\'' {
                in_string = true;
                out.push(ch);
            } else if ch == '-' && i + 1 < chars.len() && chars[i + 1] == '-' {
                break; // commentaire → on coupe jusqu'à la fin de ligne
            } else {
                out.push(ch);
            }
            i += 1;
        }
        cleaned_lines.push(out.trim_end().to_string());
    }
    cleaned_lines.join("\n").trim().to_string()
}

/// Longueur du tag dollar commençant en `i` (`$$` ou `$tag$`, tag =
/// lettre/underscore suivi d'alphanumériques/underscores) — parité de la
/// regex `\$[A-Za-z_][A-Za-z0-9_]*\$|\$\$`. `None` si pas de tag valide.
fn match_dollar_tag(chars: &[char], i: usize) -> Option<usize> {
    if chars[i] != '$' {
        return None;
    }
    if i + 1 < chars.len() && chars[i + 1] == '$' {
        return Some(2);
    }
    let mut j = i + 1;
    let first = *chars.get(j)?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    j += 1;
    while j < chars.len() && (chars[j].is_ascii_alphanumeric() || chars[j] == '_') {
        j += 1;
    }
    if j < chars.len() && chars[j] == '$' {
        Some(j - i + 1)
    } else {
        None
    }
}

/// Split un script SQL sur `;` en ignorant les points-virgules placés dans
/// des chaînes quotées (`'…'` avec échappement `''`) ET dans les blocs
/// dollar-quoted (`$$…$$` / `$tag$…$tag$`) du plpgsql.
///
/// Un split naïf sur `;` casse les statements contenant une valeur du type
/// `VALUES ('a;b')` — le statement tronqué échoue et la donnée est perdue.
/// Sans prise en charge des blocs dollar, un CREATE FUNCTION plpgsql est
/// tronqué au premier `;` de son corps (`RETURN NEW;`) → PostgreSQL
/// « unterminated dollar-quoted string » → migration jamais appliquée,
/// re-jouée en échec à chaque boot (exemple-app 005, socle 2.34.1).
/// Parité `database.py::_split_sql_statements`.
pub fn split_sql_statements(sql: &str) -> Vec<String> {
    let chars: Vec<char> = sql.chars().collect();
    let mut statements: Vec<String> = Vec::new();
    let mut buf = String::new();
    let mut in_string = false;
    let mut dollar_tag: Option<String> = None;
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if let Some(tag) = dollar_tag.clone() {
            // Corps de bloc dollar-quoted : tout est littéral sauf la fermeture.
            let tag_chars: Vec<char> = tag.chars().collect();
            if chars[i..].starts_with(&tag_chars[..]) {
                buf.push_str(&tag);
                i += tag_chars.len();
                dollar_tag = None;
            } else {
                buf.push(ch);
                i += 1;
            }
            continue;
        }
        if in_string {
            buf.push(ch);
            if ch == '\'' {
                if i + 1 < chars.len() && chars[i + 1] == '\'' {
                    buf.push('\''); // '' échappé → un seul quote
                    i += 1;
                } else {
                    in_string = false;
                }
            }
            i += 1;
            continue;
        }
        if ch == '\'' {
            in_string = true;
            buf.push(ch);
            i += 1;
            continue;
        }
        if ch == '$' {
            // Un '$$' DANS une chaîne n'arrive jamais ici (in_string ci-dessus).
            if let Some(len) = match_dollar_tag(&chars, i) {
                let tag: String = chars[i..i + len].iter().collect();
                buf.push_str(&tag);
                dollar_tag = Some(tag);
                i += len;
                continue;
            }
            buf.push(ch);
            i += 1;
            continue;
        }
        if ch == ';' {
            statements.push(std::mem::take(&mut buf));
            i += 1;
            continue;
        }
        buf.push(ch);
        i += 1;
    }
    if !buf.is_empty() {
        statements.push(buf);
    }
    statements
}

// ---------------------------------------------------------------------------
// Runner migrations — parité apply_migrations + _migrations_dirs
// ---------------------------------------------------------------------------

/// Fichiers de migration des dossiers fusionnés, triés par nom de fichier.
/// Les dossiers inexistants sont ignorés (parité `[d for d in dirs if
/// d.is_dir()]`) ; un nom de fichier présent dans plusieurs dossiers n'est
/// conservé qu'une fois (premier dossier gagnant — copie crate = copie app).
fn collect_migration_files(dirs: &[PathBuf]) -> Result<BTreeMap<String, PathBuf>> {
    let mut by_name: BTreeMap<String, PathBuf> = BTreeMap::new();
    for dir in dirs {
        if !dir.is_dir() {
            continue;
        }
        let entries = std::fs::read_dir(dir)
            .map_err(|err| DatabaseError::Io(format!("{} : {err}", dir.display())))?;
        for entry in entries {
            let path = match entry.map_err(|err| DatabaseError::Io(err.to_string())) {
                Ok(entry) => entry.path(),
                Err(err) => return Err(err),
            };
            let is_sql = path.is_file()
                && path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("sql"));
            if !is_sql {
                continue;
            }
            let name = path
                .file_name()
                .expect("entry a un file_name")
                .to_string_lossy()
                .to_string();
            by_name.entry(name).or_insert(path);
        }
    }
    Ok(by_name)
}

/// Applique les migrations SQL des dossiers fournis (fusionnés, triés par nom
/// de fichier). Usage applicatif (miroir `_migrations_dirs`) :
///
/// ```ignore
/// let dirs = vec![
///     PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"), // socle 090+
///     PathBuf::from("/app/migrations"),                              // app 001-08x
/// ];
/// database::apply_migrations(&pool, dirs).await?;
/// ```
///
/// Chaque statement est isolé via SAVEPOINT pour éviter qu'un échec (ex :
/// colonne déjà existante) n'avorte toute la transaction PostgreSQL.
///
/// Fiabilité : une migration n'est marquée « appliquée » que si TOUS ses
/// statements passent. En cas d'échec partiel, elle n'est PAS enregistrée et
/// sera re-jouée au prochain démarrage — les migrations doivent donc être
/// idempotentes (IF NOT EXISTS, ALTER tolérant, etc.).
///
/// Retourne le nombre de migrations nouvellement appliquées.
pub async fn apply_migrations(pool: &PgPool, dirs: Vec<PathBuf>) -> Result<u32> {
    let migration_files = collect_migration_files(&dirs)?;
    if migration_files.is_empty() {
        info!("ℹ️ Pas de dossier migrations — aucune migration à appliquer");
        return Ok(0);
    }

    let mut conn = pool
        .acquire()
        .await
        .map_err(|err| DatabaseError::Connect(err.to_string()))?;
    let mut tx = conn
        .begin()
        .await
        .map_err(|err| DatabaseError::Migration(format!("BEGIN : {err}")))?;

    // Table de suivi si absente (CURRENT_TIMESTAMP : accepté par PostgreSQL
    // ET SQLite côté socle).
    run_statement(
        &mut tx,
        "CREATE TABLE IF NOT EXISTS schema_migrations (\
         version VARCHAR(10) PRIMARY KEY, \
         filename VARCHAR(255) NOT NULL, \
         applied_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP)",
    )
    .await
    .map_err(|err| DatabaseError::Migration(format!("CREATE schema_migrations : {err}")))?;

    let rows: Vec<String> = sqlx::query_scalar("SELECT version FROM schema_migrations")
        .fetch_all(&mut *tx)
        .await
        .map_err(|err| DatabaseError::Migration(format!("SELECT schema_migrations : {err}")))?;
    let applied: HashSet<String> = rows.into_iter().collect();

    let mut applied_count: u32 = 0;
    for (name, path) in migration_files {
        // Parité : version = premier champ du nom (`090_create_outbox.sql` → "090").
        let version = name.split('_').next().unwrap_or(&name).to_string();
        if applied.contains(&version) {
            continue;
        }

        info!("📦 Application de la migration {name}…");
        let sql = std::fs::read_to_string(&path)
            .map_err(|err| DatabaseError::Io(format!("{} : {err}", path.display())))?;
        let mut failed_statements: u32 = 0;
        // Strip des commentaires AVANT le split : une apostrophe dans un
        // commentaire (« d'ingestion ») ouvrirait sinon une chaîne fantôme
        // dans le splitter → tous les ';' avalés → un seul statement fusionné
        // → migration jamais appliquée (bug 2.30.2, ex. une app fine, migrations 003/006).
        for statement in split_sql_statements(&strip_sql_comments(&sql)) {
            let statement = statement.trim();
            if statement.is_empty() {
                continue;
            }
            if let Err(err) = run_statement(&mut tx, statement).await {
                failed_statements += 1;
                warn!("Migration {name} statement en échec: {err}");
            }
        }

        if failed_statements > 0 {
            // NE PAS marquer appliquée : elle sera re-jouée au prochain
            // démarrage (les statements déjà passés doivent être idempotents).
            error!(
                "❌ Migration {name} partiellement appliquée ({failed_statements} statement(s) \
                 en échec) — NON marquée appliquée, nouvelle tentative au prochain démarrage"
            );
            continue;
        }

        sqlx::query("INSERT INTO schema_migrations (version, filename) VALUES ($1, $2)")
            .bind(&version)
            .bind(&name)
            .execute(&mut *tx)
            .await
            .map_err(|err| {
                DatabaseError::Migration(format!("INSERT schema_migrations ({name}) : {err}"))
            })?;
        applied_count += 1;
        info!("✅ Migration {name} appliquée");
    }

    tx.commit()
        .await
        .map_err(|err| DatabaseError::Migration(format!("COMMIT : {err}")))?;
    Ok(applied_count)
}

/// Exécute un statement sous savepoint : échec isolé (ROLLBACK TO), succès
/// libéré (RELEASE) — parité SAVEPOINT migration_stmt / RELEASE /
/// ROLLBACK TO du runner Python.
async fn run_statement<'a>(
    tx: &mut Transaction<'a, sqlx::Postgres>,
    statement: &str,
) -> std::result::Result<(), sqlx::Error> {
    sqlx::query("SAVEPOINT migration_stmt")
        .execute(&mut **tx)
        .await?;
    match sqlx::query(statement).execute(&mut **tx).await {
        Ok(_) => {
            sqlx::query("RELEASE SAVEPOINT migration_stmt")
                .execute(&mut **tx)
                .await?;
            Ok(())
        }
        Err(err) => {
            sqlx::query("ROLLBACK TO SAVEPOINT migration_stmt")
                .execute(&mut **tx)
                .await?;
            Err(err)
        }
    }
}

// ---------------------------------------------------------------------------
// Tests unitaires — splitter/stripper (aucune base requise, couverts aussi
// par tests/test_database.rs côté intégration)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_match_dollar_tag_parity_regex() {
        let chars: Vec<char> = "$$;".chars().collect();
        assert_eq!(match_dollar_tag(&chars, 0), Some(2));
        let chars: Vec<char> = "$fn$ x".chars().collect();
        assert_eq!(match_dollar_tag(&chars, 0), Some(4));
        let chars: Vec<char> = "$1 x".chars().collect(); // placeholder, pas un tag
        assert_eq!(match_dollar_tag(&chars, 0), None);
        let chars: Vec<char> = "$unterminated".chars().collect();
        assert_eq!(match_dollar_tag(&chars, 0), None);
        let chars: Vec<char> = "$-bad$".chars().collect();
        assert_eq!(match_dollar_tag(&chars, 0), None);
    }

    #[test]
    fn test_split_empty_and_trailing() {
        assert!(split_sql_statements("").is_empty());
        assert_eq!(split_sql_statements("SELECT 1;"), vec!["SELECT 1"]);
        // Buf résiduel non vide (espaces) → poussé, parité Python `if buf:`.
        assert_eq!(split_sql_statements("SELECT 1; "), vec!["SELECT 1", " "]);
    }
}
