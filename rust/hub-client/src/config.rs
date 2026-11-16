// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

//! Configuration applicative — parité stricte avec `hub_socle/config.py`.
//!
//! Mêmes noms de variables d'environnement, mêmes valeurs par défaut, mêmes
//! validators pydantic (chaîne vide → `None` pour les champs optionnels, ports
//! Hub vides → défauts legacy). Lecture : `.env` (best-effort via dotenvy,
//! absent = ok) puis variables d'environnement du process.
//!
//! Extensions Rust (plan « Variante Rust », §3) : `BACKEND_KIND`,
//! `APP_HUB_CLIENT_VERSION`, `APP_SOCLE_TARGET`, `APP_WORKERS`,
//! `ITEMS_MAX_NAME_LENGTH` (extra settings app — miroir
//! `register_settings_extra` canari).
//!
//! Pour les tests : [`Config::from_map`] injecte les valeurs sans toucher à
//! l'environnement du process (résolution contrôleur).

use std::collections::BTreeMap;
use std::net::UdpSocket;
use std::path::{Path, PathBuf};

/// Version de l'app : `/app/VERSION` (Docker) → `./VERSION` (host dev) →
/// `"0.0.0"`. Parité : `hub_socle.config.get_app_version`.
pub fn app_version() -> String {
    app_version_from_paths(&[PathBuf::from("/app/VERSION"), PathBuf::from("./VERSION")])
}

/// Variante injectable de [`app_version`] : chaîne d'ancres explicite,
/// retombée sur `"0.0.0"` si aucune ne répond.
pub fn app_version_from_paths(paths: &[PathBuf]) -> String {
    for path in paths {
        if let Ok(content) = std::fs::read_to_string(path) {
            let trimmed = content.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    "0.0.0".to_string()
}

/// True si on tourne dans un conteneur Docker. Parité :
/// `hub_socle.config.is_running_in_docker`.
pub fn is_running_in_docker() -> bool {
    if Path::new("/.dockerenv").exists() {
        return true;
    }
    std::fs::read_to_string("/proc/1/cgroup")
        .map(|cgroup| cgroup.contains("docker"))
        .unwrap_or(false)
}

/// IP de l'hôte Docker vue depuis un conteneur : `APP_HOST` (la plus fiable)
/// → `HUB_HOST` (app sur le même serveur que le Hub) → connexion UDP 8.8.8.8
/// (IP non-Docker uniquement). Parité : `hub_socle.config.get_docker_host_ip`.
pub fn get_docker_host_ip() -> Option<String> {
    if let Ok(app_host) = std::env::var("APP_HOST") {
        if !app_host.is_empty() {
            return Some(app_host);
        }
    }
    if let Ok(hub_host) = std::env::var("HUB_HOST") {
        if !hub_host.is_empty() {
            return Some(hub_host);
        }
    }
    udp_detect_ip().filter(|ip| !ip.starts_with("172."))
}

/// IP de l'interface utilisée pour joindre 8.8.8.8 (connexion UDP :
/// aucun paquet émis, détection d'interface seulement). `None` sans réseau.
fn udp_detect_ip() -> Option<String> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:80").ok()?;
    Some(socket.local_addr().ok()?.ip().to_string())
}

/// IP locale de la machine : IP de l'hôte Docker si conteneur, sinon
/// interface principale, sinon `"127.0.0.1"`. Parité :
/// `hub_socle.config.get_local_ip`.
pub fn local_ip() -> String {
    if is_running_in_docker() {
        if let Some(ip) = get_docker_host_ip() {
            return ip;
        }
    }
    udp_detect_ip().unwrap_or_else(|| "127.0.0.1".to_string())
}

/// Configuration de l'application. Champs = variables d'environnement socle
/// (mêmes noms, cf. `hub_socle/config.py:116-207`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    // Identité de l'application
    pub app_slug: String,
    pub app_name: String,
    pub app_description: String,
    /// Host de cette app (apps sur serveur distant) ; None = auto-détecté.
    pub app_host: Option<String>,

    // Ports HTTP
    pub api_port: u16,
    pub frontend_port: u16,

    // HTTPS
    pub https_enabled: bool,
    pub frontend_https_port: Option<u16>,

    // Hub — auto-détecté si non spécifié
    pub hub_host: Option<String>,
    pub hub_internal_host: Option<String>,
    pub hub_api_port: u16,
    pub hub_frontend_port: u16,

    // Base de données PostgreSQL
    pub postgres_host: String,
    pub postgres_port: u16,
    pub postgres_user: String,
    pub postgres_password: String,
    pub postgres_db: String,

    // M2M (Machine-to-Machine)
    pub is_shared: bool,
    /// Sans credentials M2M : le register passe par le flux standard
    /// (bootstrap/cachefile) — parité `config.py:151-154`.
    pub m2m_client_id: Option<String>,
    pub m2m_client_secret: Option<String>,

    // Hub Transfert (module opt-in)
    pub hub_transfert_enabled: bool,
    pub hub_transfert_slug: String,

    // Storage / Uploads
    pub uploads_dir: String,

    // Environnement
    pub debug: bool,
    /// Synchro de l'heure Hub pour l'horodatage des logs (secondes).
    pub hub_time_sync_interval: u32,
    /// Inclure les fichiers uploadés dans le backup ZIP.
    pub backup_include_files: bool,
    /// Endpoints de demo/test — désactiver en production.
    pub enable_demo_endpoints: bool,

    // Extensions Rust (plan « Variante Rust », §3)
    /// Type de backend du template (`python` défaut socle, `rust` apps générées).
    pub backend_kind: String,
    /// Version de hub-client embarquée (défaut None ; les apps générées la
    /// fixent dans le .env, cf. plan Task 11).
    pub app_hub_client_version: Option<String>,
    /// Version du socle Python ciblée par la parité (None = non déclarée).
    pub app_socle_target: Option<String>,
    /// Workers runtime — défaut `num_cpus`.
    pub app_workers: usize,
    /// Garde métier de démonstration des apps — longueur maximale du nom
    /// (titre) d'un item, 422 au-delà. Extra settings app : miroir du
    /// `register_settings_extra` canari (`ITEMS_MAX_NAME_LENGTH`: (int, 120)).
    pub items_max_name_length: usize,
}

impl Config {
    /// Lecture `.env` (best-effort, absent = ok) puis variables
    /// d'environnement avec défauts socle. Parité : `Settings()` pydantic
    /// (l'env réel a priorité sur le `.env`, dotenvy n'écrase pas).
    pub fn from_env() -> Config {
        // Best-effort : fichier absent ou illisible → env process seul.
        let _ = dotenvy::from_filename(".env");
        Config::from_lookup(|key| std::env::var(key).ok())
    }

    /// Variante injectable (tests) : mêmes règles de lecture, source = map.
    pub fn from_map(map: &BTreeMap<String, String>) -> Config {
        Config::from_lookup(|key| map.get(key).cloned())
    }

    fn from_lookup<F>(lookup: F) -> Config
    where
        F: Fn(&str) -> Option<String>,
    {
        Config {
            app_slug: get_or(&lookup, "APP_SLUG", "mon-app"),
            app_name: get_or(&lookup, "APP_NAME", "Mon Application"),
            app_description: get_or(
                &lookup,
                "APP_DESCRIPTION",
                "Template d'application avec authentification Hub",
            ),
            app_host: get_opt(&lookup, "APP_HOST"),
            api_port: get_or_parse(&lookup, "API_PORT", 9045),
            frontend_port: get_or_parse(&lookup, "FRONTEND_PORT", 4250),
            https_enabled: get_bool(&lookup, "HTTPS_ENABLED", false),
            frontend_https_port: get_opt_parse(&lookup, "FRONTEND_HTTPS_PORT"),
            hub_host: get_opt(&lookup, "HUB_HOST"),
            hub_internal_host: get_opt(&lookup, "HUB_INTERNAL_HOST"),
            hub_api_port: get_or_parse(&lookup, "HUB_API_PORT", 8000),
            hub_frontend_port: get_or_parse(&lookup, "HUB_FRONTEND_PORT", 80),
            postgres_host: get_or(&lookup, "POSTGRES_HOST", "postgres"),
            postgres_port: get_or_parse(&lookup, "POSTGRES_PORT", 5432),
            postgres_user: get_or(&lookup, "POSTGRES_USER", "app_user"),
            postgres_password: get_or(&lookup, "POSTGRES_PASSWORD", "app_password"),
            postgres_db: get_or(&lookup, "POSTGRES_DB", "app_db"),
            is_shared: get_bool(&lookup, "IS_SHARED", false),
            m2m_client_id: get_opt(&lookup, "M2M_CLIENT_ID"),
            m2m_client_secret: get_opt(&lookup, "M2M_CLIENT_SECRET"),
            hub_transfert_enabled: get_bool(&lookup, "HUB_TRANSFERT_ENABLED", false),
            hub_transfert_slug: get_or(&lookup, "HUB_TRANSFERT_SLUG", "exemple-app"),
            uploads_dir: get_or(&lookup, "UPLOADS_DIR", "/app/uploads"),
            debug: get_bool(&lookup, "DEBUG", false),
            hub_time_sync_interval: get_or_parse(&lookup, "HUB_TIME_SYNC_INTERVAL", 300),
            backup_include_files: get_bool(&lookup, "BACKUP_INCLUDE_FILES", true),
            enable_demo_endpoints: get_bool(&lookup, "ENABLE_DEMO_ENDPOINTS", false),
            backend_kind: get_or(&lookup, "BACKEND_KIND", "python"),
            app_hub_client_version: get_opt(&lookup, "APP_HUB_CLIENT_VERSION"),
            app_socle_target: get_opt(&lookup, "APP_SOCLE_TARGET"),
            app_workers: get_or_parse(&lookup, "APP_WORKERS", num_cpus::get()),
            items_max_name_length: get_or_parse(&lookup, "ITEMS_MAX_NAME_LENGTH", 120),
        }
    }

    /// Version de l'app (cf. [`app_version`]). Parité : `APP_VERSION`.
    pub fn app_version(&self) -> String {
        app_version()
    }

    /// IP locale de la machine (cf. [`local_ip`]). Parité : `Settings.local_ip`.
    pub fn local_ip(&self) -> String {
        local_ip()
    }

    /// Host du Hub (auto-détecté si non spécifié). Parité : `Settings.hub_host`.
    pub fn hub_host(&self) -> String {
        self.hub_host.clone().unwrap_or_else(local_ip)
    }

    /// Host interne du Hub pour les appels backend (défaut = hub_host).
    /// Parité : `Settings.hub_internal_host`.
    pub fn hub_internal_host(&self) -> String {
        match &self.hub_internal_host {
            Some(host) => host.clone(),
            None => self.hub_host(),
        }
    }

    /// URL complète de l'API Hub (HTTP). Parité : `Settings.hub_api_url`.
    pub fn hub_api_url(&self) -> String {
        format!("http://{}:{}", self.hub_host(), self.hub_api_port)
    }

    /// URL interne de l'API Hub pour les appels backend.
    /// Parité : `Settings.hub_api_internal_url`.
    pub fn hub_api_internal_url(&self) -> String {
        format!("http://{}:{}", self.hub_internal_host(), self.hub_api_port)
    }

    /// URL complète du frontend Hub (HTTP). Parité : `Settings.hub_frontend_url`.
    pub fn hub_frontend_url(&self) -> String {
        format!("http://{}:{}", self.hub_host(), self.hub_frontend_port)
    }

    /// Host de cette application (APP_HOST ou IP locale auto-détectée).
    /// Parité : `Settings.app_host`.
    pub fn app_host(&self) -> String {
        self.app_host.clone().unwrap_or_else(local_ip)
    }

    /// True si cette app est sur un serveur distant du Hub.
    /// Parité : `Settings.is_remote_app`.
    pub fn is_remote_app(&self) -> bool {
        self.app_host() != self.hub_host()
    }

    /// URL de l'API de cette application (HTTP). Parité : `Settings.api_url`.
    pub fn api_url(&self) -> String {
        format!("http://{}:{}", self.app_host(), self.api_port)
    }

    /// URL du frontend de cette application (HTTP).
    /// Parité : `Settings.frontend_url`.
    pub fn frontend_url(&self) -> String {
        format!("http://{}:{}", self.app_host(), self.frontend_port)
    }

    /// URL de connexion PostgreSQL (driver Rust, ex. sqlx). Parité :
    /// `Settings.database_url_sync` (la variante Python `+asyncpg` n'a pas
    /// d'équivalent côté Rust).
    pub fn database_url(&self) -> String {
        format!(
            "postgresql://{}:{}@{}:{}/{}",
            self.postgres_user,
            self.postgres_password,
            self.postgres_host,
            self.postgres_port,
            self.postgres_db
        )
    }
}

/// String : valeur présente (même vide — parité pydantic pour les champs
/// requis non-validators), sinon défaut socle.
fn get_or<F: Fn(&str) -> Option<String>>(lookup: &F, key: &str, default: &str) -> String {
    lookup(key).unwrap_or_else(|| default.to_string())
}

/// Option<String> : valeur non vide, sinon None (parité validator
/// `empty_str_to_none` ; Python traite "" comme falsy au même titre que None).
fn get_opt<F: Fn(&str) -> Option<String>>(lookup: &F, key: &str) -> Option<String> {
    lookup(key).filter(|value| !value.is_empty())
}

/// Entier : valeur parsée, vide/non parsable → défaut socle.
/// (Dérogation assumée : pydantic lèverait une ValidationError.)
fn get_or_parse<F, T>(lookup: &F, key: &str, default: T) -> T
where
    F: Fn(&str) -> Option<String>,
    T: std::str::FromStr,
{
    lookup(key)
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(default)
}

/// Option<entier> : valeur parsée, vide/absente → None (parité validator
/// `empty_str_to_none` sur FRONTEND_HTTPS_PORT).
fn get_opt_parse<F, T>(lookup: &F, key: &str) -> Option<T>
where
    F: Fn(&str) -> Option<String>,
    T: std::str::FromStr,
{
    match lookup(key) {
        Some(value) if !value.is_empty() => value.trim().parse().ok(),
        _ => None,
    }
}

/// Booléen : true/false/1/0/yes/no/on/off insensible à la casse (parité
/// pydantic), vide/non reconnu → défaut socle.
fn get_bool<F: Fn(&str) -> Option<String>>(lookup: &F, key: &str, default: bool) -> bool {
    lookup(key)
        .and_then(|value| parse_bool(&value))
        .unwrap_or(default)
}

fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}
