// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

//! Tests de parité config ↔ socle Python (`hub_socle/config.py`).
//!
//! Injection via `Config::from_map()` (résolution contrôleur) : déterministe,
//! sans toucher aux variables d'environnement du process de test.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use hub_client::config::{app_version, app_version_from_paths, Config};

/// Construit une map env de test.
fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

static TMP_SEQ: AtomicUsize = AtomicUsize::new(0);

/// Dossier temporaire unique (pas de crate `tempfile` — hors deps du groupe).
fn temp_dir() -> PathBuf {
    let n = TMP_SEQ.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("hub-client-test-{}-{}", std::process::id(), n));
    fs::create_dir_all(&dir).expect("créer le dossier temporaire");
    dir
}

#[test]
fn test_defaults_match_socle() {
    let cfg = Config::from_map(&map(&[]));
    // Identité (config.py:120-126)
    assert_eq!(cfg.app_slug, "mon-app");
    assert_eq!(cfg.app_name, "Mon Application");
    assert_eq!(
        cfg.app_description,
        "Template d'application avec authentification Hub"
    );
    assert_eq!(cfg.app_host, None);
    // Ports HTTP (config.py:129-130)
    assert_eq!(cfg.api_port, 9045);
    assert_eq!(cfg.frontend_port, 4250);
    // HTTPS (config.py:133-134)
    assert!(!cfg.https_enabled);
    assert_eq!(cfg.frontend_https_port, None);
    // Hub (config.py:137-140)
    assert_eq!(cfg.hub_host, None);
    assert_eq!(cfg.hub_internal_host, None);
    assert_eq!(cfg.hub_api_port, 8000);
    assert_eq!(cfg.hub_frontend_port, 80);
    // PostgreSQL (config.py:143-147)
    assert_eq!(cfg.postgres_host, "postgres");
    assert_eq!(cfg.postgres_port, 5432);
    assert_eq!(cfg.postgres_user, "app_user");
    assert_eq!(cfg.postgres_password, "app_password");
    assert_eq!(cfg.postgres_db, "app_db");
    // M2M (config.py:150-154)
    assert!(!cfg.is_shared);
    assert_eq!(cfg.m2m_client_id, None);
    assert_eq!(cfg.m2m_client_secret, None);
    // Hub Transfert (config.py:157-158)
    assert!(!cfg.hub_transfert_enabled);
    assert_eq!(cfg.hub_transfert_slug, "exemple-app");
    // Storage / environnement (config.py:161-179)
    assert_eq!(cfg.uploads_dir, "/app/uploads");
    assert!(!cfg.debug);
    assert_eq!(cfg.hub_time_sync_interval, 300);
    assert!(cfg.backup_include_files);
    assert!(!cfg.enable_demo_endpoints);
    // Extensions Rust (plan « Variante Rust », §3)
    assert_eq!(cfg.backend_kind, "python");
    assert_eq!(cfg.app_hub_client_version, None);
    assert_eq!(cfg.app_socle_target, None);
    assert!(cfg.app_workers >= 1, "APP_WORKERS défaut = num_cpus");
}

#[test]
fn test_database_url_format() {
    let cfg = Config::from_map(&map(&[]));
    assert_eq!(
        cfg.database_url(),
        "postgresql://app_user:app_password@postgres:5432/app_db"
    );
}

#[test]
fn test_database_url_override() {
    let cfg = Config::from_map(&map(&[
        ("POSTGRES_HOST", "db.interne"),
        ("POSTGRES_PORT", "6543"),
        ("POSTGRES_USER", "bob"),
        ("POSTGRES_PASSWORD", "s3cret"),
        ("POSTGRES_DB", "appdb"),
    ]));
    assert_eq!(
        cfg.database_url(),
        "postgresql://bob:s3cret@db.interne:6543/appdb"
    );
}

#[test]
fn test_env_override() {
    let cfg = Config::from_map(&map(&[
        ("APP_SLUG", "canary-rust"),
        ("API_PORT", "9100"),
        ("DEBUG", "true"),
        ("IS_SHARED", "1"),
        ("BACKUP_INCLUDE_FILES", "false"),
    ]));
    assert_eq!(cfg.app_slug, "canary-rust");
    assert_eq!(cfg.api_port, 9100);
    assert!(cfg.debug);
    assert!(cfg.is_shared);
    assert!(!cfg.backup_include_files);
}

#[test]
fn test_bool_parsing_socle() {
    // pydantic : true/false/1/0/yes/no/on/off, insensible à la casse
    for v in ["true", "TRUE", "True", "1", "yes", "YES", "on", "On"] {
        let cfg = Config::from_map(&map(&[("DEBUG", v)]));
        assert!(cfg.debug, "DEBUG={v} devrait valoir true");
    }
    for v in ["false", "FALSE", "False", "0", "no", "NO", "off", "Off"] {
        let cfg = Config::from_map(&map(&[("DEBUG", v)]));
        assert!(!cfg.debug, "DEBUG={v} devrait valoir false");
    }
}

#[test]
fn test_empty_string_becomes_none() {
    // validator empty_str_to_none (config.py:181-193) — étendu aux Option
    // (décision rapport G1 : "" ≡ absent, Python traite "" comme falsy).
    let cfg = Config::from_map(&map(&[
        ("APP_HOST", ""),
        ("HUB_HOST", ""),
        ("HUB_INTERNAL_HOST", ""),
        ("FRONTEND_HTTPS_PORT", ""),
        ("M2M_CLIENT_ID", ""),
        ("M2M_CLIENT_SECRET", ""),
    ]));
    assert_eq!(cfg.app_host, None);
    assert_eq!(cfg.hub_host, None);
    assert_eq!(cfg.hub_internal_host, None);
    assert_eq!(cfg.frontend_https_port, None);
    assert_eq!(cfg.m2m_client_id, None);
    assert_eq!(cfg.m2m_client_secret, None);
}

#[test]
fn test_empty_hub_ports_default() {
    // validator empty_port_to_default (config.py:195-201) :
    // Hub legacy — ces variables peuvent manquer du .env (subst docker compose).
    let cfg = Config::from_map(&map(&[("HUB_API_PORT", ""), ("HUB_FRONTEND_PORT", "")]));
    assert_eq!(cfg.hub_api_port, 8000);
    assert_eq!(cfg.hub_frontend_port, 80);
}

#[test]
fn test_invalid_port_falls_back_to_default() {
    // Dérogation Rust assumée (rapport G1) : valeur non parsable → défaut,
    // alors que pydantic lèverait une ValidationError au boot.
    let cfg = Config::from_map(&map(&[("API_PORT", "pas-un-port")]));
    assert_eq!(cfg.api_port, 9045);
}

#[test]
fn test_https_and_frontend_https_port() {
    let cfg = Config::from_map(&map(&[
        ("HTTPS_ENABLED", "true"),
        ("FRONTEND_HTTPS_PORT", "4251"),
    ]));
    assert!(cfg.https_enabled);
    assert_eq!(cfg.frontend_https_port, Some(4251));
}

#[test]
fn test_hub_urls() {
    let cfg = Config::from_map(&map(&[
        ("HUB_HOST", "hub.example.fr"),
        ("HUB_API_PORT", "8000"),
        ("HUB_FRONTEND_PORT", "443"),
    ]));
    assert_eq!(cfg.hub_host(), "hub.example.fr");
    // HUB_INTERNAL_HOST absent → hub_host (config.py:222)
    assert_eq!(cfg.hub_internal_host(), "hub.example.fr");
    assert_eq!(cfg.hub_api_url(), "http://hub.example.fr:8000");
    assert_eq!(cfg.hub_api_internal_url(), "http://hub.example.fr:8000");
    assert_eq!(cfg.hub_frontend_url(), "http://hub.example.fr:443");
}

#[test]
fn test_hub_internal_host_override() {
    let cfg = Config::from_map(&map(&[
        ("HUB_HOST", "hub.example.fr"),
        ("HUB_INTERNAL_HOST", "hub.interne"),
    ]));
    assert_eq!(cfg.hub_api_internal_url(), "http://hub.interne:8000");
}

#[test]
fn test_app_host_explicit() {
    // APP_HOST explicite → utilisé tel quel (config.py:250)
    let cfg = Config::from_map(&map(&[("APP_HOST", "app.example.fr")]));
    assert_eq!(cfg.app_host(), "app.example.fr");
    assert_eq!(cfg.api_url(), "http://app.example.fr:9045");
    assert_eq!(cfg.frontend_url(), "http://app.example.fr:4250");
}

#[test]
fn test_urls_fallback_local_ip() {
    // Sans APP_HOST ni HUB_HOST : fallback IP locale détectée (UDP 8.8.8.8,
    // connect() sans paquet émis — testable sans réseau).
    let cfg = Config::from_map(&map(&[]));
    let host = cfg.app_host();
    assert!(!host.is_empty(), "IP locale ou 127.0.0.1 attendue");
    assert!(cfg.hub_api_url().starts_with("http://"));
}

#[test]
fn test_app_workers_env_and_default() {
    let cfg = Config::from_map(&map(&[("APP_WORKERS", "7")]));
    assert_eq!(cfg.app_workers, 7);
    let cfg = Config::from_map(&map(&[]));
    assert!(cfg.app_workers >= 1);
}

#[test]
fn test_extensions_rust() {
    let cfg = Config::from_map(&map(&[
        ("BACKEND_KIND", "rust"),
        ("APP_HUB_CLIENT_VERSION", "0.1.0"),
        ("APP_SOCLE_TARGET", "2.36.1"),
    ]));
    assert_eq!(cfg.backend_kind, "rust");
    assert_eq!(cfg.app_hub_client_version.as_deref(), Some("0.1.0"));
    assert_eq!(cfg.app_socle_target.as_deref(), Some("2.36.1"));
}

#[test]
fn test_items_max_name_length_extra_settings() {
    // Extra settings app (miroir register_settings_extra canari : (int, 120))
    // — défaut 120, surcharge lue via Config (garde métier items → 422).
    let cfg = Config::from_map(&map(&[]));
    assert_eq!(cfg.items_max_name_length, 120);
    let cfg = Config::from_map(&map(&[("ITEMS_MAX_NAME_LENGTH", "5")]));
    assert_eq!(cfg.items_max_name_length, 5);
    // Non parsable → défaut socle (parité des autres champs numériques).
    let cfg = Config::from_map(&map(&[("ITEMS_MAX_NAME_LENGTH", "abc")]));
    assert_eq!(cfg.items_max_name_length, 120);
}

#[test]
fn test_version_fallback_chain() {
    // (a) aucune ancre → "0.0.0"
    assert_eq!(app_version_from_paths(&[]), "0.0.0");
    // (b) uniquement des ancres inexistantes → "0.0.0"
    assert_eq!(
        app_version_from_paths(&[PathBuf::from("/n-existe-pas/VERSION")]),
        "0.0.0"
    );
    // (c) ancre existante → contenu trimé
    let dir = temp_dir();
    let version_file = dir.join("VERSION");
    fs::write(&version_file, "9.9.9\n").unwrap();
    assert_eq!(
        app_version_from_paths(std::slice::from_ref(&version_file)),
        "9.9.9"
    );
    // (d) chaîne : première ancre absente → la suivante est lue
    assert_eq!(
        app_version_from_paths(&[PathBuf::from("/n-existe-pas/VERSION"), version_file]),
        "9.9.9"
    );
    fs::remove_dir_all(&dir).ok();
    // (e) chaîne canonique : /app/VERSION puis ./VERSION n'existent pas dans
    //     l'arbre de test → fallback "0.0.0" (parité get_app_version).
    assert_eq!(app_version(), "0.0.0");
}
