// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

//! Tests de parité database ↔ socle Python (`hub_socle/database.py`) :
//! pool sqlx (max 15 ≈ 5+10, acquire 30 s, idle 1800 s, test_before_acquire),
//! runner migrations (fusion triée par nom, schema_migrations, savepoint par
//! statement, migration marquée appliquée SEULEMENT si tous ses statements
//! passent — sinon re-jouée).
//!
//! Les tests d'intégration exigent un PostgreSQL : `DATABASE_URL` (ou
//! `HUB_TEST_DATABASE_URL`). Chaque test crée sa base jetable
//! `hub_client_test_<ns>` puis la supprime. SANS `DATABASE_URL`, les tests
//! d'intégration se sautent silencieusement (voir rust/README.md) ; les tests
//! unitaires (splitter/stripper SQL) tournent partout.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use sqlx::PgPool;

use hub_client::config::Config;
use hub_client::database::{apply_migrations, connect, split_sql_statements, strip_sql_comments};

// ---------------------------------------------------------------------------
// Harness — base jetable par test, skip gracieux sans DATABASE_URL
// ---------------------------------------------------------------------------

struct TestDb {
    admin: PgPool,
    pool: PgPool,
    name: String,
}

/// Remplace le dernier segment (nom de base) de l'URL, query string conservée.
fn swap_dbname(url: &str, dbname: &str) -> String {
    let (core, query) = match url.split_once('?') {
        Some((c, q)) => (c, Some(q)),
        None => (url, None),
    };
    let base = core.rsplit_once('/').map(|(b, _)| b).unwrap_or(core);
    match query {
        Some(q) => format!("{base}/{dbname}?{q}"),
        None => format!("{base}/{dbname}"),
    }
}

async fn setup_test_db() -> Option<TestDb> {
    let base = std::env::var("DATABASE_URL")
        .or_else(|_| std::env::var("HUB_TEST_DATABASE_URL"))
        .ok()
        .filter(|u| !u.is_empty())?;
    let admin = match PgPool::connect(&base).await {
        Ok(pool) => pool,
        Err(err) => {
            eprintln!("⏭️ SKIP test database : DATABASE_URL injoignable ({err})");
            return None;
        }
    };
    let name = format!(
        "hub_client_test_{}",
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
    );
    // Identifiant généré côté test (aucune entrée utilisateur) : interpolation sûre.
    if let Err(err) = sqlx::query(&format!("CREATE DATABASE {name}"))
        .execute(&admin)
        .await
    {
        eprintln!("⏭️ SKIP test database : CREATE DATABASE impossible ({err})");
        return None;
    }
    let pool = match PgPool::connect(&swap_dbname(&base, &name)).await {
        Ok(pool) => pool,
        Err(err) => {
            eprintln!("⏭️ SKIP test database : connexion base test impossible ({err})");
            return None;
        }
    };
    Some(TestDb { admin, pool, name })
}

impl TestDb {
    async fn teardown(self) {
        self.pool.close().await;
        // WITH (FORCE) : tolère les connexions résiduelles (PostgreSQL ≥ 13).
        let _ = sqlx::query(&format!(
            "DROP DATABASE IF EXISTS {} WITH (FORCE)",
            self.name
        ))
        .execute(&self.admin)
        .await;
        self.admin.close().await;
    }
}

fn write_file(dir: &Path, name: &str, content: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, content).expect("écriture migration de test");
    path
}

fn config_from_url(url: &str) -> Config {
    // postgresql://user:pass@host:port/db → Config équivalente (pour connect()).
    let rest = url
        .strip_prefix("postgresql://")
        .or_else(|| url.strip_prefix("postgres://"))
        .expect("URL postgres");
    let (authority, db) = rest
        .split_once('/')
        .map(|(a, d)| (a, d.split('?').next().unwrap_or(d)))
        .unwrap_or((rest, "postgres"));
    let (userpass, hostport) = authority.split_once('@').expect("user:pass@host:port");
    let (user, pass) = userpass.split_once(':').unwrap_or((userpass, ""));
    let (host, port) = hostport.rsplit_once(':').unwrap_or((hostport, "5432"));
    let mut map = BTreeMap::new();
    map.insert("APP_SLUG".to_string(), "mon-app".to_string());
    map.insert("POSTGRES_HOST".to_string(), host.to_string());
    map.insert("POSTGRES_PORT".to_string(), port.to_string());
    map.insert("POSTGRES_USER".to_string(), user.to_string());
    map.insert("POSTGRES_PASSWORD".to_string(), pass.to_string());
    map.insert("POSTGRES_DB".to_string(), db.to_string());
    Config::from_map(&map)
}

// ---------------------------------------------------------------------------
// Pool
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_connect_pool_options() {
    let Some(db) = setup_test_db().await else {
        return;
    };
    let base = std::env::var("DATABASE_URL")
        .or_else(|_| std::env::var("HUB_TEST_DATABASE_URL"))
        .expect("URL présente (setup a réussi)");
    let cfg = config_from_url(&swap_dbname(&base, &db.name));

    let pool = connect(&cfg).await.expect("pool connecté");

    // Parité database.py:26-34 : pool_size 5 + max_overflow 10 = 15,
    // pool_timeout 30 s, pool_recycle 1800 s, pool_pre_ping (test_before_acquire).
    let options = pool.options();
    assert_eq!(options.get_max_connections(), 15, "max_connections = 5+10");
    assert_eq!(
        options.get_acquire_timeout(),
        std::time::Duration::from_secs(30)
    );
    assert_eq!(
        options.get_idle_timeout(),
        Some(std::time::Duration::from_secs(1800))
    );
    assert!(
        pool.acquire().await.is_ok(),
        "test_before_acquire : connexion vérifiée à l'emprunt"
    );
    pool.close().await;
    db.teardown().await;
}

// ---------------------------------------------------------------------------
// Runner migrations
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_migrations_applied_in_sorted_order() {
    let Some(db) = setup_test_db().await else {
        return;
    };
    let dir_a = tempfile::tempdir().expect("dir A");
    let dir_b = tempfile::tempdir().expect("dir B");
    write_file(
        dir_a.path(),
        "001_app.sql",
        "CREATE TABLE IF NOT EXISTS app_items (id INT);\n",
    );
    // 090 dépend d'une table créée par 001 : si 090 passait avant 001,
    // son INSERT échouerait et il ne serait PAS marqué appliqué.
    write_file(
        dir_b.path(),
        "090_socle.sql",
        "CREATE TABLE IF NOT EXISTS socle_marker (id INT);\n\
         INSERT INTO app_items (id) VALUES (42);\n",
    );

    // Dossiers volontairement passés en désordre : la fusion trie par NOM.
    let applied = apply_migrations(&db.pool, vec![dir_b.path().into(), dir_a.path().into()])
        .await
        .expect("migrations appliquées");
    assert_eq!(applied, 2, "001 + 090 appliquées");

    let versions: Vec<String> =
        sqlx::query_scalar("SELECT version FROM schema_migrations ORDER BY version")
            .fetch_all(&db.pool)
            .await
            .expect("schema_migrations lisible");
    assert_eq!(versions, vec!["001", "090"], "2 lignes schema_migrations");

    let app_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app_items")
        .fetch_one(&db.pool)
        .await
        .expect("app_items lisible");
    assert_eq!(app_rows, 1, "INSERT de 090 exécuté APRÈS le CREATE de 001");
    db.teardown().await;
}

#[tokio::test]
async fn test_migration_fails_atomically() {
    let Some(db) = setup_test_db().await else {
        return;
    };
    let dir = tempfile::tempdir().expect("dir");
    write_file(
        dir.path(),
        "001_replay.sql",
        "CREATE TABLE IF NOT EXISTS replay_log (id SERIAL PRIMARY KEY, note TEXT);\n\
         INSERT INTO replay_log (note) VALUES ('run');\n\
         CECI N'EST PAS DU SQL VALIDE;\n",
    );

    // 1ʳᵉ passe : statements 1-2 passent, 3ᵉ échoue → migration NON marquée.
    let applied = apply_migrations(&db.pool, vec![dir.path().into()])
        .await
        .expect("runner ne plante pas sur statement invalide");
    assert_eq!(applied, 0, "migration en échec non comptée");

    let versions: Vec<String> = sqlx::query_scalar("SELECT version FROM schema_migrations")
        .fetch_all(&db.pool)
        .await
        .expect("schema_migrations lisible");
    assert!(
        versions.is_empty(),
        "aucun INSERT schema_migrations : {versions:?}"
    );

    // La 1ʳᵉ table (CREATE avant l'erreur) est bien présente : les statements
    // passés avant l'échec restent (savepoint isolé par statement).
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM replay_log")
        .fetch_one(&db.pool)
        .await
        .expect("replay_log présente (statement 1 ok)");
    assert_eq!(rows, 1, "INSERT du statement 2 conservé");

    // Ré-exécution : le fichier est REJOUÉ (non marqué appliqué) — la 2ᵉ
    // passe ajoute une 2ᵉ ligne à replay_log (idempotence attendue des
    // migrations : CREATE IF NOT EXISTS repasse, l'INSERT dédouble).
    let applied2 = apply_migrations(&db.pool, vec![dir.path().into()])
        .await
        .expect("runner rejoue");
    assert_eq!(applied2, 0);
    let rows2: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM replay_log")
        .fetch_one(&db.pool)
        .await
        .expect("replay_log lisible");
    assert_eq!(rows2, 2, "fichier re-joué au 2ᵉ appel (2ᵉ INSERT)");
    db.teardown().await;
}

#[tokio::test]
async fn test_idempotent_rerun() {
    let Some(db) = setup_test_db().await else {
        return;
    };
    let dir = tempfile::tempdir().expect("dir");
    write_file(
        dir.path(),
        "001_ok.sql",
        "CREATE TABLE IF NOT EXISTS ok_items (id INT);\n",
    );

    let applied = apply_migrations(&db.pool, vec![dir.path().into()])
        .await
        .expect("1ʳᵉ passe");
    assert_eq!(applied, 1);
    let applied2 = apply_migrations(&db.pool, vec![dir.path().into()])
        .await
        .expect("2ᵉ passe");
    assert_eq!(
        applied2, 0,
        "2ᵉ appel → 0 appliquée (déjà en schema_migrations)"
    );

    // Copie de la crate : les fichiers socle 090/091 (copies exactes) créent
    // la table outbox attendue par l'outbox Task 7.
    let applied_socle = apply_migrations(
        &db.pool,
        vec![PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations")],
    )
    .await
    .expect("migrations socle");
    assert_eq!(applied_socle, 2, "090 + 091 appliquées");
    let outbox_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM information_schema.tables WHERE table_name = 'outbox')",
    )
    .fetch_one(&db.pool)
    .await
    .expect("outbox créée par 090");
    assert!(outbox_exists);
    let index_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pg_indexes WHERE indexname = 'idx_outbox_target_slug')",
    )
    .fetch_one(&db.pool)
    .await
    .expect("index créé par 091");
    assert!(index_exists);
    db.teardown().await;
}

#[tokio::test]
async fn test_apply_migrations_no_dirs() {
    let Some(db) = setup_test_db().await else {
        return;
    };
    // Aucun dossier existant → 0, jamais d'erreur (parité Python dirs vides).
    let applied = apply_migrations(&db.pool, vec![PathBuf::from("/inexistant/migrations")])
        .await
        .expect("dossiers absents = no-op");
    assert_eq!(applied, 0);
    db.teardown().await;
}

// ---------------------------------------------------------------------------
// Unitaires — splitter / stripper SQL (aucune base requise)
// ---------------------------------------------------------------------------

#[test]
fn test_dollar_quoted_statements_split() {
    // Corps plpgsql : les ';' internes ($$…$$) ne découpent pas, les ';'
    // dans les chaînes ('a;b' avec échappement '') non plus.
    let sql = "CREATE FUNCTION f() RETURNS trigger AS $$
BEGIN
  NEW.updated_at := NOW();
  RAISE NOTICE 'a;b';
  RETURN NEW;
END;
$$ LANGUAGE plpgsql;
INSERT INTO t VALUES ('a;b'); INSERT INTO t VALUES ('x''y;z');
CREATE INDEX idx ON t (col);";
    let statements = split_sql_statements(sql);
    assert_eq!(statements.len(), 4, "statements: {statements:?}");
    assert!(statements[0].contains("$$"), "bloc dollar intact");
    assert!(
        statements[0].contains("RETURN NEW;"),
        "corps fonction non tronqué"
    );
    assert_eq!(
        statements[1].trim(),
        "INSERT INTO t VALUES ('a;b')",
        "';' interne à la chaîne non découpant"
    );
    assert_eq!(
        statements[2].trim(),
        "INSERT INTO t VALUES ('x''y;z')",
        "échappement '' intact"
    );
    assert!(statements[3].trim().starts_with("CREATE INDEX"));

    // Tag dollar nommé ($fn$…$fn$) et $ imbriqué ignoré hors bloc.
    let sql2 = "DO $fn$ BEGIN RAISE NOTICE ';$'; END $fn$; SELECT 1;";
    let statements2 = split_sql_statements(sql2);
    assert_eq!(statements2.len(), 2, "tag nommé : {statements2:?}");
    assert!(statements2[0].contains("';$'"));

    // Split naïf : chaîne vide → aucun statement.
    assert!(split_sql_statements("").is_empty());
}

#[test]
fn test_strip_comments_string_aware() {
    // Apostrophe dans un commentaire (« d'ingestion ») : ne doit PAS ouvrir
    // une chaîne fantôme (bug 2.30.2) ; '--' dans une chaîne : préservé.
    let sql = "-- commentaire ligne entière avec apostrophe d'ingestion\n\
               CREATE TABLE t (id INT); -- trailing avec d'une\n\
               INSERT INTO t VALUES ('a -- b');\n";
    let cleaned = strip_sql_comments(sql);
    assert!(
        !cleaned.contains("d'ingestion"),
        "commentaires retirés : {cleaned:?}"
    );
    assert!(cleaned.contains("CREATE TABLE t (id INT);"));
    assert!(cleaned.contains("'a -- b'"), "chaîne intacte : {cleaned:?}");
    assert!(
        !cleaned.contains("trailing"),
        "commentaire fin de ligne retiré"
    );

    // Échappement '' dans une chaîne traverse le stripper.
    let sql2 = "INSERT INTO t VALUES ('l''exemple'); -- note d'apparition\n";
    let cleaned2 = strip_sql_comments(sql2);
    assert!(
        cleaned2.contains("'l''exemple'"),
        "échappement '' intact : {cleaned2:?}"
    );
    assert!(!cleaned2.contains("d'apparition"));

    // Round-trip : strip PUIS split (ordre imposé, cf. bug 2.30.2).
    let sql3 = "-- tête d'apostrophe\nINSERT INTO u VALUES ('v;w'); -- queue d'une\n";
    let statements = split_sql_statements(&strip_sql_comments(sql3));
    assert_eq!(
        statements.len(),
        1,
        "un seul statement après strip : {statements:?}"
    );
}
