// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

//! Authentification Hub — validation JWT RS256, rôles, extracteurs axum.
//!
//! Parité stricte avec `hub_socle/auth.py` :
//! - cascade de validation : JWKS cache mémoire (TTL 1800 s) → clé PEM
//!   (cache 3600 s) → cache disque `storage/hub_jwks_cache.json` (max 7 jours,
//!   même Hub uniquement) — le décodage ne fait JAMAIS d'appel réseau ;
//! - `kid` inconnu → refresh JWKS (verrou anti-stampede) + un seul retry,
//!   l'erreur remonte en 401 si la clé reste inconnue (rotation non propagée) ;
//! - reconnexion en arrière-plan : cooldown 10 s, max 5 tentatives, backoff
//!   60 s après épuisement ([`RECONNECT_COOLDOWN_SECONDS`],
//!   [`MAX_RECONNECT_ATTEMPTS`], [`RECONNECT_BACKOFF_SECONDS`]) ;
//! - rôles hiérarchiques [`RoleLevel`] : VIEWER=1, USER=2, MANAGER=3, ADMIN=4,
//!   SERVICE=3 ; mapping strings `viewer|user|manager|admin|service` ;
//! - [`TokenPayload`] : sub, apps (app→rôle), token_type, exp, iat, jti,
//!   roles, tags, tags_primary (extraction tolérante : malformé → `None`).
//!
//! **Parité exacte auth.py:499-504** : validation = RS256 + `verify_exp`
//! UNIQUEMENT — ni `aud` ni `iss` ne sont validés (le Hub est le seul
//! émetteur, réseau Docker interne). Leeway 0 (défaut PyJWT) et aucune claim
//! `exp` obligatoire (`required_spec_claims` vidé : un token sans `exp` passe,
//! comme PyJWT).
//!
//! Extracteurs axum (miroir des dépendances FastAPI) :
//!
//! ```ignore
//! use std::sync::Arc;
//! use axum::routing::get;
//! use axum::{Extension, Router};
//! use hub_client::auth::{require_role, HubAuth, HubUser, RoleGuard, RoleLevel};
//!
//! let auth = Arc::new(HubAuth::new(config.clone()));
//! auth.initialize().await; // warm-up JWKS, best-effort (Hub down = ok)
//!
//! let app = Router::new()
//!     // route libre : `async fn handler(user: HubUser)`
//!     .route("/me", get(me_handler))
//!     // route gated : Extension(require_role(MIN)) + handler(guard: RoleGuard)
//!     .route("/admin", get(admin_handler)
//!         .route_layer(Extension(require_role(RoleLevel::ADMIN))))
//!     .layer(Extension(auth)); // Arc<HubAuth> rendu aux extracteurs
//!
//! async fn me_handler(user: HubUser) -> String { user.user.sub }
//! async fn admin_handler(guard: RoleGuard) -> String { guard.payload().sub }
//! ```
//!
//! - bearer absent → 401 `{"detail":"Token d'authentification requis"}`
//!   (+ `WWW-Authenticate: Bearer`) ;
//! - bearer invalide/expiré → 401 avec le détail Python (`Token expiré`,
//!   `Token invalide: …`, `Clé de signature inconnue…`) ;
//! - rôle insuffisant → 403
//!   `{"detail":"Rôle insuffisant. Requis: <min>, Actuel: <rôle>"}` ;
//! - fail-closed : une route gate doit poser `Extension(require_role(min))`
//!   (sinon 500) ; un niveau de rôle invalide est structurellement impossible
//!   en Rust ([`RoleLevel`] typé — l'équivalent du `ValueError` Python).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};

use crate::registry::atomic_tmp_path;

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Utc};
use jsonwebtoken::errors::ErrorKind;
use jsonwebtoken::{decode, decode_header, Algorithm, DecodingKey, Validation};
use serde::Deserialize;
use serde_json::{json, Value};
use tracing::{debug, error, info, warn};

use crate::config::Config;
use crate::registry::{build_http_client, Clock, SystemClock};

// ---------------------------------------------------------------------------
// Constantes de parité (copiées du socle, verbatim)
// ---------------------------------------------------------------------------

/// TTL du cache mémoire JWKS (30 min) — parité `JWKS_CACHE_TTL_SECONDS`.
pub const JWKS_CACHE_TTL_SECONDS: i64 = 1800;
/// TTL du cache PEM fallback (1 h) — parité `PEM_CACHE_TTL_SECONDS`.
pub const PEM_CACHE_TTL_SECONDS: i64 = 3600;
/// Âge max du cache disque (7 jours) — parité `PERSISTENT_CACHE_MAX_AGE_DAYS`.
pub const PERSISTENT_CACHE_MAX_AGE_DAYS: i64 = 7;
/// Chemin du cache persistant (relatif au cwd du conteneur) — parité
/// `JWKS_PERSISTENT_CACHE_PATH`. Substituable en test via
/// [`HubAuth::with_cache_path`] (aucune écriture hors conteneur en test).
pub const JWKS_PERSISTENT_CACHE_PATH: &str = "storage/hub_jwks_cache.json";

/// Délai min entre deux tentatives de reconnexion — parité
/// `HubAuth.RECONNECT_COOLDOWN_SECONDS`.
pub const RECONNECT_COOLDOWN_SECONDS: i64 = 10;
/// Nombre max de tentatives de reconnexion — parité
/// `HubAuth.MAX_RECONNECT_ATTEMPTS`.
pub const MAX_RECONNECT_ATTEMPTS: u32 = 5;
/// Pause après épuisement des tentatives — parité
/// `HubAuth.RECONNECT_BACKOFF_SECONDS`.
pub const RECONNECT_BACKOFF_SECONDS: i64 = 60;

// ---------------------------------------------------------------------------
// Erreurs
// ---------------------------------------------------------------------------

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("Token expiré")]
    Expired,
    #[error("Token invalide: {0}")]
    Invalid(String),
    /// Kid absent du cache après refresh + retry (parité
    /// `JWKSKeyUnknownError` intercepté par `_decode_token_resilient`).
    #[error("Clé de signature inconnue après rafraîchissement JWKS: {0}")]
    UnknownKey(String),
    #[error("Service d'authentification non disponible (aucun cache JWKS ni clé PEM)")]
    Unavailable,
    #[error("Clé PEM non disponible")]
    PemUnavailable,
    #[error("Erreur interne lors de la validation du token : {0}")]
    Internal(String),
    #[error("{0}")] // extraction requirement manquant, clé PEM illisible…
    Configuration(String),
}

// ---------------------------------------------------------------------------
// Rôles — parité RoleLevel (IntEnum) + ROLE_MAPPING
// ---------------------------------------------------------------------------

/// Niveau de rôle hiérarchique. Wrapper typé sur l'entier de parité : deux
/// constructeurs partagent la valeur 3 (MANAGER et SERVICE), comme l'IntEnum
/// Python — et un niveau inconnu est inconstruible (fail-closed structural).
/// Champ privé : une valeur arbitraire est inconstruible hors de ce module
/// (ledger G3) — lecture via [`RoleLevel::level`] uniquement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RoleLevel(i32);

impl RoleLevel {
    pub const VIEWER: RoleLevel = RoleLevel(1);
    pub const USER: RoleLevel = RoleLevel(2);
    pub const MANAGER: RoleLevel = RoleLevel(3);
    pub const ADMIN: RoleLevel = RoleLevel(4);
    /// Service account = niveau manager (parité `SERVICE = 3`).
    pub const SERVICE: RoleLevel = RoleLevel(3);

    /// Niveau numérique (comparaisons `< min` du gate).
    pub fn level(self) -> i32 {
        self.0
    }

    /// Mapping strings → niveau, parité `ROLE_MAPPING` (`viewer`, `user`,
    /// `manager`, `admin`, `service`). Rôle inconnu → `None` (jamais
    /// d'élévation silencieuse).
    pub fn from_role_name(name: &str) -> Option<RoleLevel> {
        match name.trim().to_ascii_lowercase().as_str() {
            "viewer" => Some(Self::VIEWER),
            "user" => Some(Self::USER),
            "manager" => Some(Self::MANAGER),
            "admin" => Some(Self::ADMIN),
            "service" => Some(Self::SERVICE),
            _ => None,
        }
    }

    /// Nom du rôle exigé pour les messages d'erreur — parité Python où
    /// `require_role(min_role)` capture le NOM (`auth.py:852` :
    /// « Rôle insuffisant. Requis: {min_role}, Actuel: {role_name} »).
    /// MANAGER et SERVICE partagent le niveau 3 : côté socle,
    /// `require_role("service")` n'existe pas (les routes service passent
    /// par `require_service_account`) → « manager » par défaut au niveau 3.
    pub fn gate_name(self) -> &'static str {
        match self.level() {
            1 => "viewer",
            2 => "user",
            4 => "admin",
            _ => "manager",
        }
    }
}

// ---------------------------------------------------------------------------
// TokenPayload
// ---------------------------------------------------------------------------

fn default_token_type() -> String {
    "user".to_string()
}

/// Extraction tolérante de `tags` (dict slug → liste de str) : type inattendu
/// ou contenu malformé → `None` (jamais d'erreur — parité `_safe_tags`).
fn safe_tags<'de, D>(deserializer: D) -> Result<Option<Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<Value>::deserialize(deserializer)?;
    Ok(raw.filter(|value| {
        value
            .as_object()
            .map(|obj| {
                obj.values().all(|v| {
                    v.as_array()
                        .is_some_and(|list| list.iter().all(Value::is_string))
                })
            })
            .unwrap_or(false)
    }))
}

/// Extraction tolérante de `tags_primary` (dict slug → str) — parité
/// `_safe_tags_primary`.
fn safe_tags_primary<'de, D>(deserializer: D) -> Result<Option<Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<Value>::deserialize(deserializer)?;
    Ok(raw.filter(|value| {
        value
            .as_object()
            .map(|obj| obj.values().all(Value::is_string))
            .unwrap_or(false)
    }))
}

/// Payload décodé du token JWT — parité `TokenPayload` Python.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct TokenPayload {
    #[serde(default)]
    pub sub: String,
    /// Rôles par application {app_slug: role}.
    #[serde(default)]
    pub apps: HashMap<String, String>,
    /// "user" ou "service" — claim `type` (alias legacy `token_type`),
    /// défaut "user" (parité `payload.get("type", payload.get("token_type"))`).
    #[serde(rename = "type", alias = "token_type", default = "default_token_type")]
    pub token_type: String,
    #[serde(default)]
    pub exp: usize,
    #[serde(default)]
    pub iat: usize,
    #[serde(default)]
    pub jti: String,
    /// Rôles globaux (claim `roles`, compat métier).
    #[serde(default)]
    pub roles: Vec<String>,
    /// Préférences {slug: [valeurs]} — `None` si absent ou malformé.
    #[serde(default, deserialize_with = "safe_tags")]
    pub tags: Option<Value>,
    /// Valeur principale par catégorie {slug: str} — `None` si absent/malformé.
    #[serde(default, deserialize_with = "safe_tags_primary")]
    pub tags_primary: Option<Value>,
}

impl TokenPayload {
    /// Rôle pour une application spécifique — parité `get_app_role`.
    pub fn get_app_role(&self, app_slug: &str) -> Option<&str> {
        self.apps.get(app_slug).map(String::as_str)
    }

    /// Niveau de rôle pour une application (0 si absente/inconnue) — parité
    /// `get_app_role_level`.
    pub fn get_app_role_level(&self, app_slug: &str) -> i32 {
        self.get_app_role(app_slug)
            .and_then(RoleLevel::from_role_name)
            .map(RoleLevel::level)
            .unwrap_or(0)
    }

    /// Service account (M2M) — trois signaux acceptés (parité
    /// `is_service_account`) : type de token, claim global `roles` portant
    /// `service_account`, ou rôle app littéral `service`.
    pub fn is_service_account(&self) -> bool {
        self.token_type == "service"
            || self.token_type == "service_account"
            || self.roles.iter().any(|r| r == "service_account")
            || self.apps.values().any(|r| r == "service")
    }
}

// ---------------------------------------------------------------------------
// État interne
// ---------------------------------------------------------------------------

/// Parse une clé JWK brute (`{"kty":"RSA","kid":…,"n":…,"e":…}`) en
/// [`DecodingKey`] — jsonwebtoken 9 consomme son type `Jwk`, pas `Value`.
fn decoding_key_from_jwk(raw: &Value) -> std::result::Result<DecodingKey, String> {
    let jwk: jsonwebtoken::jwk::Jwk =
        serde_json::from_value(raw.clone()).map_err(|err| format!("JWK invalide : {err}"))?;
    DecodingKey::from_jwk(&jwk).map_err(|err| err.to_string())
}

#[derive(Default)]
struct AuthState {
    /// Cache local {kid: clé} — alimenté UNIQUEMENT par les fetchs asynchrones
    /// (initialize/refresh) et le cache disque : `validate` ne fait jamais de
    /// réseau (parité `_jwks_keys_cache`).
    jwks_keys: HashMap<String, DecodingKey>,
    /// JWKS brutes (pour le cache disque `keys[]`).
    jwks_raw: Vec<Value>,
    cached_key_fetched_at: Option<DateTime<Utc>>,
    jwks_available: bool,
    hub_reachable: bool,
    public_key: Option<String>,
    public_key_fetched_at: Option<DateTime<Utc>>,
}

impl AuthState {
    fn memory_cache_expired(&self, now: DateTime<Utc>) -> bool {
        match self.cached_key_fetched_at {
            None => true,
            Some(at) => (now - at).num_seconds() >= JWKS_CACHE_TTL_SECONDS,
        }
    }
}

#[derive(Default)]
struct ReconnectState {
    in_progress: bool,
    last_attempt: Option<DateTime<Utc>>,
    attempt_count: u32,
    blocked_until: Option<DateTime<Utc>>,
}

// ---------------------------------------------------------------------------
// HubAuth
// ---------------------------------------------------------------------------

/// Gestion de l'authentification via le Hub (parité `HubAuth`).
///
/// Stratégie : JWKS (standard OIDC, rotation sans redéploiement) → clé PEM
/// statique → cache disque. Le token n'est jamais loggé (convention parc).
pub struct HubAuth {
    config: Arc<Config>,
    cache_path: PathBuf,
    clock: Arc<dyn Clock>,
    http: reqwest::Client,
    state: Mutex<AuthState>,
    /// Verrou du refresh JWKS (anti-stampede si plusieurs requêtes découvrent
    /// le même kid inconnu) — parité `_jwks_refresh_lock`.
    refresh_lock: tokio::sync::Mutex<()>,
    reconnect: Mutex<ReconnectState>,
    /// Référence faible vers l'`Arc<HubAuth>` porteur (via [`HubAuth::new_arc`])
    /// pour les reconnexions en tâche de fond : ne prolonge pas la vie de
    /// l'instance (l'équivalent sans fuite d'`asyncio.create_task` Python).
    weak_self: OnceLock<Weak<HubAuth>>,
}

impl HubAuth {
    /// Nouvelle instance (cache disque au chemin socle `storage/…`,
    /// horloge système). En production, préférer [`HubAuth::new_arc`] pour
    /// activer la reconnexion en arrière-plan.
    pub fn new(config: Arc<Config>) -> HubAuth {
        HubAuth {
            config,
            cache_path: PathBuf::from(JWKS_PERSISTENT_CACHE_PATH),
            clock: Arc::new(SystemClock),
            http: build_http_client(),
            state: Mutex::new(AuthState {
                jwks_available: true,
                hub_reachable: true,
                ..AuthState::default()
            }),
            refresh_lock: tokio::sync::Mutex::new(()),
            reconnect: Mutex::new(ReconnectState::default()),
            weak_self: OnceLock::new(),
        }
    }

    /// Variante `Arc` : installe la référence interne permettant aux
    /// reconnexions de tourner en tâche de fond (parité `schedule_reconnect`).
    pub fn new_arc(config: Arc<Config>) -> Arc<HubAuth> {
        Arc::new_cyclic(|weak| {
            let auth = HubAuth::new(config);
            let _ = auth.weak_self.set(weak.clone());
            auth
        })
    }

    /// Variante `Arc` avec cache disque redirigé (tests : tmpdir — aucune
    /// écriture hors conteneur ; même mécanique de reconnexion de fond que
    /// [`HubAuth::new_arc`]).
    pub fn new_arc_with_cache_path(config: Arc<Config>, cache_path: PathBuf) -> Arc<HubAuth> {
        Arc::new_cyclic(|weak| {
            let auth = HubAuth::new(config).with_cache_path(cache_path);
            let _ = auth.weak_self.set(weak.clone());
            auth
        })
    }

    /// Chemin du cache disque (tests : tmpdir — prod inchangée).
    pub fn with_cache_path(mut self, path: PathBuf) -> HubAuth {
        self.cache_path = path;
        self
    }

    /// Injection de l'horloge (tests : TTL/âge du cache sans sleep réel).
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> HubAuth {
        self.clock = clock;
        self
    }

    fn lock_state(&self) -> MutexGuard<'_, AuthState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_reconnect(&self) -> MutexGuard<'_, ReconnectState> {
        self.reconnect
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    // -- initialize / fetchs --------------------------------------------------

    /// Initialise l'authentification en récupérant les clés du Hub. Cascade :
    /// 1. JWKS depuis le Hub (méthode recommandée),
    /// 2. cache persistant sur disque (si Hub indisponible),
    /// 3. clé PEM statique (dernier recours).
    ///
    /// Best-effort : ne renvoie JAMAIS d'erreur (parité — un Hub down au
    /// démarrage ne doit pas bloquer le boot de l'app). Parité `initialize`.
    pub async fn initialize(&self) -> Result<(), AuthError> {
        match self.fetch_jwks_keys().await {
            Ok((raw, keys)) => {
                {
                    let mut state = self.lock_state();
                    state.jwks_keys = keys;
                    state.jwks_raw = raw.clone();
                    state.cached_key_fetched_at = Some(self.clock.now_utc());
                    state.jwks_available = true;
                    state.hub_reachable = true;
                }
                self.save_persistent_cache(&raw);
                info!(
                    "✅ Authentification Hub initialisée (JWKS, cache {JWKS_CACHE_TTL_SECONDS}s)"
                );
                return Ok(());
            }
            Err(err) => {
                warn!("⚠️ JWKS indisponible depuis le Hub: {err}");
                let mut state = self.lock_state();
                state.jwks_available = false;
                state.hub_reachable = false;
            }
        }

        // Tentative 2 : cache persistant sur disque.
        if let Some((raw, keys)) = self.load_persistent_cache() {
            info!("✅ Authentification Hub initialisée (cache persistant)");
            let mut state = self.lock_state();
            state.jwks_keys = keys;
            state.jwks_raw = raw;
        }

        // Tentative 3 : clé PEM statique (fallback).
        if self.refresh_pem_key().await {
            info!("✅ Authentification Hub initialisée (clé PEM)");
        } else {
            error!("❌ Impossible d'initialiser l'authentification Hub");
        }
        Ok(())
    }

    /// Force le rafraîchissement du cache JWKS (kid inconnu, endpoint de
    /// diagnostic). Verrou anti-stampede ; retourne un statut sérialisable
    /// (parité `refresh_jwks_cache`).
    pub async fn refresh_jwks_cache(&self) -> Value {
        let _guard = self.refresh_lock.lock().await;
        let old = {
            let state = self.lock_state();
            json!({
                "jwks_available": state.jwks_available,
                "hub_reachable": state.hub_reachable,
            })
        };

        match self.fetch_jwks_keys().await {
            Ok((raw, keys)) => {
                {
                    let mut state = self.lock_state();
                    state.jwks_keys = keys;
                    state.jwks_raw = raw;
                    state.cached_key_fetched_at = Some(self.clock.now_utc());
                    state.jwks_available = true;
                    state.hub_reachable = true;
                }
                json!({
                    "success": true,
                    "message": "Cache JWKS rafraîchi avec succès",
                    "previous_status": old,
                    "new_status": {
                        "jwks_available": true,
                        "hub_reachable": true,
                        "cached_at": self.clock.now_utc().to_rfc3339(),
                    },
                })
            }
            Err(err) => {
                self.lock_state().hub_reachable = false;
                json!({
                    "success": false,
                    "message": format!("Impossible de rafraîchir le cache JWKS: {err}"),
                    "previous_status": old,
                    "new_status": {
                        "jwks_available": false,
                        "hub_reachable": false,
                    },
                })
            }
        }
    }

    /// Rafraîchit la clé PEM depuis le Hub — parité `_refresh_pem_key`.
    /// Réponse attendue : `{"public_key": "<PEM>"}` (hub_client.py:989-991).
    async fn refresh_pem_key(&self) -> bool {
        let url = format!("{}/api/auth/public-key", self.config.hub_api_internal_url());
        let result = match self.http.get(&url).send().await {
            Ok(response) if response.status().is_success() => response
                .json::<Value>()
                .await
                .map_err(|err| format!("JSON invalide : {err}"))
                .and_then(|body| {
                    body.get("public_key")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .filter(|pem| !pem.is_empty())
                        .ok_or_else(|| "réponse sans public_key".to_string())
                }),
            Ok(response) => Err(format!("HTTP {}", response.status())),
            Err(err) => Err(err.to_string()),
        };
        match result {
            Ok(public_key) => {
                let mut state = self.lock_state();
                state.public_key = Some(public_key);
                state.public_key_fetched_at = Some(self.clock.now_utc());
                info!("✅ Clé PEM récupérée (fallback)");
                true
            }
            Err(err) => {
                error!("❌ Erreur récupération clé PEM: {err}");
                false
            }
        }
    }

    /// Fetch JWKS : `GET {hub_api_internal_url}/api/auth/.well-known/jwks.json`.
    /// Retourne (clés brutes, map kid→DecodingKey).
    async fn fetch_jwks_keys(
        &self,
    ) -> std::result::Result<(Vec<Value>, HashMap<String, DecodingKey>), String> {
        let url = format!(
            "{}/api/auth/.well-known/jwks.json",
            self.config.hub_api_internal_url()
        );
        let response = self
            .http
            .get(&url)
            .send()
            .await
            .map_err(|err| format!("{url}: {err}"))?;
        if !response.status().is_success() {
            return Err(format!("{} : HTTP {}", url, response.status()));
        }
        let body: Value = response
            .json()
            .await
            .map_err(|err| format!("{url} : JSON invalide ({err})"))?;
        let keys = body
            .get("keys")
            .and_then(Value::as_array)
            .cloned()
            .ok_or_else(|| format!("{url} : réponse sans tableau 'keys'"))?;

        let mut map = HashMap::new();
        for key in &keys {
            match (
                key.get("kid").and_then(Value::as_str),
                decoding_key_from_jwk(key),
            ) {
                (Some(kid), Ok(decoding)) => {
                    map.insert(kid.to_string(), decoding);
                }
                (Some(kid), Err(err)) => warn!("⚠️ Clé JWKS kid={kid:?} non cachée: {err}"),
                (None, _) => warn!("⚠️ Clé JWKS sans kid non cachée"),
            }
        }
        if map.is_empty() {
            return Err(format!("{url} : aucune clé exploitable"));
        }
        Ok((keys, map))
    }

    // -- cache disque ----------------------------------------------------------

    /// Sauvegarde `{"keys":…, "cached_at":iso, "hub_url":…}` — parité
    /// `_save_key_to_persistent_cache`. Écriture atomique : tmp
    /// `<cible>.tmp.<pid>` dans le même répertoire puis rename (un lecteur
    /// concurrent sur un volume partagé ne lit jamais un JSON déchiré).
    fn save_persistent_cache(&self, keys: &[Value]) -> bool {
        if let Some(parent) = self.cache_path.parent() {
            if let Err(err) = std::fs::create_dir_all(parent) {
                warn!("⚠️ Impossible de créer {}: {err}", parent.display());
                return false;
            }
        }
        let cache_data = json!({
            "keys": keys,
            "cached_at": self.clock.now_utc().to_rfc3339(),
            "hub_url": self.config.hub_api_internal_url(),
        });
        let write = |content: String| -> std::io::Result<()> {
            use std::io::Write;
            // tmp unique `<cible>.tmp.<pid>.<uuid4>` même répertoire (parité
            // crate Rust / socle Python — cf. registry::atomic_tmp_path).
            let tmp = atomic_tmp_path(&self.cache_path);
            let write_result = (|| -> std::io::Result<()> {
                let mut file = std::fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .open(&tmp)?;
                file.write_all(content.as_bytes())?;
                file.sync_all().ok();
                drop(file);
                std::fs::rename(&tmp, &self.cache_path)?;
                Ok(())
            })();
            // Purge du tmp sur TOUT échec (ouverture, écriture, rename) —
            // jamais de résidu (revue : purge pas seulement sur rename).
            if write_result.is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
            write_result
        };
        match serde_json::to_string_pretty(&cache_data)
            .map_err(|err| std::io::Error::other(err.to_string()))
            .and_then(write)
        {
            Ok(()) => {
                info!(
                    "✅ Cache JWKS persistant sauvegardé: {}",
                    self.cache_path.display()
                );
                true
            }
            Err(err) => {
                warn!("⚠️ Impossible de sauvegarder le cache JWKS persistant: {err}");
                false
            }
        }
    }

    /// Charge le cache disque : rejeté si > 7 jours ou Hub différent — parité
    /// `_load_key_from_persistent_cache`.
    fn load_persistent_cache(&self) -> Option<(Vec<Value>, HashMap<String, DecodingKey>)> {
        let path: &Path = &self.cache_path;
        if !path.exists() {
            debug!("Cache JWKS persistant non trouvé");
            return None;
        }
        let load = || -> std::result::Result<(Vec<Value>, HashMap<String, DecodingKey>), String> {
            let content = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
            let cache_data: Value = serde_json::from_str(&content).map_err(|e| e.to_string())?;
            let cached_at: DateTime<Utc> = cache_data
                .get("cached_at")
                .and_then(Value::as_str)
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .ok_or("cached_at absent ou non ISO")?
                .with_timezone(&Utc);
            let age_days = (self.clock.now_utc() - cached_at).num_days();
            if age_days > PERSISTENT_CACHE_MAX_AGE_DAYS {
                return Err(format!(
                    "Cache JWKS persistant trop ancien ({age_days} jours > {PERSISTENT_CACHE_MAX_AGE_DAYS})"
                ));
            }
            if cache_data.get("hub_url").and_then(Value::as_str)
                != Some(self.config.hub_api_internal_url().as_str())
            {
                return Err("Cache JWKS persistant provient d'un Hub différent".to_string());
            }
            let keys: Vec<Value> = cache_data
                .get("keys")
                .and_then(Value::as_array)
                .cloned()
                .ok_or("tableau 'keys' absent")?;
            let mut map = HashMap::new();
            for key in &keys {
                match (
                    key.get("kid").and_then(Value::as_str),
                    decoding_key_from_jwk(key),
                ) {
                    (Some(kid), Ok(decoding)) => {
                        map.insert(kid.to_string(), decoding);
                    }
                    _ => warn!("⚠️ Clé du cache persistant ignorée (kid absent/illisible)"),
                }
            }
            if map.is_empty() {
                return Err("aucune clé exploitable dans le cache".to_string());
            }
            info!("✅ Cache JWKS persistant chargé (âge: {age_days} jour(s))");
            Ok((keys, map))
        };
        match load() {
            Ok(found) => Some(found),
            Err(err) => {
                warn!("⚠️ Erreur lecture cache JWKS persistant: {err}");
                None
            }
        }
    }

    /// Statut du cache JWKS (mémoire + disque + PEM) pour l'endpoint de
    /// diagnostic `/api/health/detailed` — parité `get_jwks_cache_status`.
    pub fn jwks_cache_status(&self) -> Value {
        let now = self.clock.now_utc();
        let state = self.lock_state();
        let memory_age = state
            .cached_key_fetched_at
            .map(|at| (now - at).num_seconds());
        let persistent_cache_info = match std::fs::read_to_string(&self.cache_path)
            .ok()
            .and_then(|content| serde_json::from_str::<Value>(&content).ok())
        {
            Some(cache_data) => match cache_data
                .get("cached_at")
                .and_then(Value::as_str)
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            {
                Some(cached_at) => {
                    let cached_at = cached_at.with_timezone(&Utc);
                    json!({
                        "exists": true,
                        "cached_at": cached_at.to_rfc3339(),
                        "age_seconds": (now - cached_at).num_seconds(),
                        "age_days": (now - cached_at).num_days(),
                        "hub_url": cache_data.get("hub_url"),
                    })
                }
                None => json!({ "exists": true, "error": "Impossible de lire le cache" }),
            },
            None => json!({ "exists": false }),
        };
        json!({
            "jwks_available": state.jwks_available,
            "hub_reachable": state.hub_reachable,
            "memory_cache": {
                "has_keys": !state.jwks_keys.is_empty(),
                "fetched_at": state.cached_key_fetched_at.map(|t| t.to_rfc3339()),
                "age_seconds": memory_age,
                "expired": state.memory_cache_expired(now),
                "ttl_seconds": JWKS_CACHE_TTL_SECONDS,
            },
            "persistent_cache": persistent_cache_info,
            "pem_fallback": {
                "available": state.public_key.is_some(),
                "fetched_at": state.public_key_fetched_at.map(|t| t.to_rfc3339()),
            },
        })
    }

    // -- validation -------------------------------------------------------------

    /// Validation RS256 + exp UNIQUEMENT — parité exacte auth.py:499-504 :
    /// pas de validation `aud`/`iss` (le Hub est le seul émetteur, réseau
    /// interne), leeway 0 et `exp` non requise (défauts PyJWT).
    fn build_validation() -> Validation {
        let mut validation = Validation::new(Algorithm::RS256);
        validation.validate_exp = true;
        validation.validate_aud = false;
        validation.leeway = 0;
        validation.required_spec_claims = HashSet::new();
        validation
    }

    /// Décode et valide un token avec cascade + reprise kid inconnu — parité
    /// `decode_token` + `_decode_token_resilient` :
    /// 1. cache local par kid (aucun réseau),
    /// 2. clé PEM en cache,
    /// 3. kid inconnu → refresh JWKS + UN seul retry → 401 si toujours inconnu.
    pub async fn validate(&self, token: &str) -> Result<TokenPayload, AuthError> {
        match self.decode_resilient(token) {
            Ok(payload) => Ok(payload),
            Err(AuthError::UnknownKey(_)) => {
                debug!("🔄 kid inconnu — refresh JWKS puis retry unique");
                let _ = self.refresh_jwks_cache().await;
                match self.decode_resilient(token) {
                    Ok(payload) => Ok(payload),
                    Err(AuthError::UnknownKey(detail)) => Err(AuthError::UnknownKey(detail)),
                    Err(other) => Err(other),
                }
            }
            Err(other) => Err(other),
        }
    }

    /// Décode avec le cache local (kid → clé) puis PEM — AUCUN réseau — parité
    /// `_try_decode` + `_decode_with_jwks` + `_decode_with_pem`. Un kid absent
    /// du header (token illisible) est traité comme clé inconnue
    /// (auth.py:494-498) → cascade PEM, sinon refresh + retry puis 401.
    fn decode_resilient(&self, token: &str) -> Result<TokenPayload, AuthError> {
        let kid = decode_header(token).ok().and_then(|header| header.kid);

        let (pem, jwks_available): (Option<String>, bool) = {
            let state = self.lock_state();
            if let Some(kid) = kid.as_deref() {
                if let Some(key) = state.jwks_keys.get(kid) {
                    let key = key.clone();
                    // Succès JWKS : Hub joignable, cache rafraîchi (parité
                    // _try_decode:604-605). Expired/Invalid remontent TELLES
                    // QUELLES (jamais cascades vers PEM — auth.py:607-609).
                    let payload = self.decode_with_key(token, &key)?;
                    drop(state);
                    let mut state = self.lock_state();
                    state.hub_reachable = true;
                    state.cached_key_fetched_at = Some(self.clock.now_utc());
                    return Ok(payload);
                }
            }
            (state.public_key.clone(), state.jwks_available)
        };

        if let Some(pem) = pem {
            if !jwks_available {
                self.schedule_reconnect();
            }
            info!("⚠️ Fallback sur clé PEM en cache");
            return self.decode_with_pem(token, &pem);
        }

        if jwks_available {
            self.schedule_reconnect();
            let keys = self.lock_state().jwks_keys.len();
            return Err(AuthError::UnknownKey(format!(
                "Kid {kid:?} absent du cache JWKS local ({keys} clé(s) en cache)"
            )));
        }
        // JWKS indisponible, aucun fallback → 503 (parité auth.py:626-629).
        Err(AuthError::Unavailable)
    }

    fn decode_with_key(&self, token: &str, key: &DecodingKey) -> Result<TokenPayload, AuthError> {
        decode::<TokenPayload>(token, key, &Self::build_validation())
            .map(|data| data.claims)
            .map_err(|err| match err.kind() {
                ErrorKind::ExpiredSignature => AuthError::Expired,
                _ => AuthError::Invalid(err.to_string()),
            })
    }

    fn decode_with_pem(&self, token: &str, pem: &str) -> Result<TokenPayload, AuthError> {
        let key = DecodingKey::from_rsa_pem(pem.as_bytes())
            .map_err(|err| AuthError::Internal(format!("clé PEM invalide : {err}")))?;
        self.decode_with_key(token, &key)
    }

    // -- reconnexion en arrière-plan ---------------------------------------------

    /// Une tentative est-elle autorisée ? (cooldown 10 s, blocage 60 s après
    /// 5 échecs, compteur remis à zéro en sortie de blocage) — parité
    /// `_can_attempt_reconnect`.
    fn can_attempt_reconnect(&self) -> bool {
        let now = self.clock.now_utc();
        let mut reconnect = self.lock_reconnect();
        if let Some(until) = reconnect.blocked_until {
            if now < until {
                return false;
            }
            reconnect.blocked_until = None;
            reconnect.attempt_count = 0;
        }
        if let Some(last) = reconnect.last_attempt {
            if (now - last).num_seconds() < RECONNECT_COOLDOWN_SECONDS {
                return false;
            }
        }
        true
    }

    /// Planifie une reconnexion en tâche de fond (Hub détecté indisponible).
    /// No-op si déjà joignable, en cours, en cooldown, hors runtime tokio ou
    /// sans référence interne (`new()` seul) — parité `schedule_reconnect`.
    fn schedule_reconnect(&self) {
        if self.lock_state().hub_reachable {
            return;
        }
        if !self.can_attempt_reconnect() {
            return;
        }
        if tokio::runtime::Handle::try_current().is_err() {
            debug!("Pas de runtime tokio — reconnexion ignorée (parité Python sans loop)");
            return;
        }
        {
            let mut reconnect = self.lock_reconnect();
            if reconnect.in_progress {
                return;
            }
            reconnect.in_progress = true;
            reconnect.last_attempt = Some(self.clock.now_utc());
            reconnect.attempt_count += 1;
        }
        let this = match self.weak_self.get().and_then(Weak::upgrade) {
            Some(arc) => arc,
            None => {
                // HubAuth::new() seul : pas de tâche de fond possible sans
                // posséder l'Arc. Remettre le flag.
                self.lock_reconnect().in_progress = false;
                return;
            }
        };
        tokio::spawn(async move {
            this.background_reconnect().await;
        });
    }

    /// Tentative de reconnexion effective (initialize) + gestion du backoff —
    /// parité `_trigger_background_reconnect`.
    async fn background_reconnect(&self) {
        let count = self.lock_reconnect().attempt_count;
        info!("🔄 Tentative de reconnexion au Hub ({count}/{MAX_RECONNECT_ATTEMPTS})…");
        let _ = self.initialize().await;

        let (jwks_available, hub_reachable) = {
            let state = self.lock_state();
            (state.jwks_available, state.hub_reachable)
        };
        let mut reconnect = self.lock_reconnect();
        reconnect.in_progress = false;
        if jwks_available && hub_reachable {
            info!("✅ Reconnexion au Hub réussie!");
            reconnect.attempt_count = 0;
            reconnect.blocked_until = None;
        } else {
            warn!(
                "⚠️ Reconnexion échouée (tentative {})",
                reconnect.attempt_count
            );
            if reconnect.attempt_count >= MAX_RECONNECT_ATTEMPTS {
                reconnect.blocked_until = Some(
                    self.clock.now_utc() + chrono::Duration::seconds(RECONNECT_BACKOFF_SECONDS),
                );
                warn!("⏳ Trop de tentatives échouées, pause de {RECONNECT_BACKOFF_SECONDS}s");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Extracteurs axum — parité get_current_user / require_role
// ---------------------------------------------------------------------------

fn auth_rejection(status: StatusCode, detail: &str) -> Response {
    let mut response = (status, Json(json!({ "detail": detail }))).into_response();
    if status == StatusCode::UNAUTHORIZED {
        response
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    }
    response
}

fn auth_rejection_for(err: AuthError) -> Response {
    match err {
        // Parité auth.py:559-567 : expiré → « Token expiré », invalide →
        // « Token invalide: … », kid inconnu → « Clé de signature
        // inconnue… » — le détail EST le message de l'erreur (401 +
        // WWW-Authenticate: Bearer), pas un message générique.
        AuthError::Expired | AuthError::Invalid(_) | AuthError::UnknownKey(_) => {
            auth_rejection(StatusCode::UNAUTHORIZED, &err.to_string())
        }
        AuthError::Unavailable | AuthError::PemUnavailable => {
            auth_rejection(StatusCode::SERVICE_UNAVAILABLE, &err.to_string())
        }
        AuthError::Internal(_) | AuthError::Configuration(_) => {
            error!("❌ {err}");
            auth_rejection(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string())
        }
    }
}

fn bearer_token(parts: &Parts) -> Option<String> {
    let value = parts.headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let token = value
        .strip_prefix("Bearer ")
        .or_else(|| value.strip_prefix("bearer "))?
        .trim();
    if token.is_empty() {
        None
    } else {
        Some(token.to_string())
    }
}

/// Utilisateur courant : extracteur axum miroir de la dépendance FastAPI
/// `get_current_user`. Exige `Extension(Arc<HubAuth>)` sur le routeur.
/// Bearer absent → 401 `{"detail":"Token d'authentification requis"}`
/// (parité auth.py:777-781, HTTPBearer `auto_error=False`) ;
/// bearer invalide → 401 avec le message de l'erreur de validation,
/// tous deux + `WWW-Authenticate: Bearer`.
pub struct HubUser {
    pub user: TokenPayload,
}

impl<S> FromRequestParts<S> for HubUser
where
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let auth = parts
            .extensions
            .get::<Arc<HubAuth>>()
            .ok_or_else(|| {
                AuthError::Configuration(
                    "HubAuth absent des extensions — montez Extension(Arc<HubAuth>) sur le routeur"
                        .to_string(),
                )
            })
            .map_err(|err| auth_rejection_for(err))?;
        let token = bearer_token(parts).ok_or_else(|| {
            auth_rejection(StatusCode::UNAUTHORIZED, "Token d'authentification requis")
        })?;
        let user = auth.validate(&token).await.map_err(auth_rejection_for)?;
        Ok(HubUser { user })
    }
}

/// Exigence de rôle produite par [`require_role`] — à poser en
/// `Extension` sur la (ou les) route(s) gated, lue par l'extracteur
/// [`RoleGuard`].
#[derive(Debug, Clone, Copy)]
pub struct RoleRequirement {
    pub(crate) min: RoleLevel,
}

/// Gate de rôle minimal — parité `require_role(min_role)` FastAPI. Retourne
/// l'exigence à poser en `Extension` de route ; l'extracteur [`RoleGuard`]
/// l'applique (fail-closed : route gate sans Extension → 500).
///
/// Usage :
/// ```ignore
/// use axum::Extension;
/// use hub_client::auth::{require_role, RoleGuard, RoleLevel};
///
/// // Route gated : gate explicite + extracteur garde dans le handler.
/// let app = Router::new().route(
///     "/admin",
///     get(admin_handler).route_layer(Extension(require_role(RoleLevel::ADMIN))),
/// );
/// async fn admin_handler(guard: RoleGuard) -> String { guard.payload().sub }
/// ```
///
/// Niveau inconnu impossible par construction ([`RoleLevel`] typé) —
/// l'équivalent Rust du `ValueError` fail-closed Python.
pub fn require_role(min: RoleLevel) -> RoleRequirement {
    RoleRequirement { min }
}

/// Garde de route gated : valide le token (comme [`HubUser`]) puis le rôle
/// de l'app courante (`get_app_role_level(APP_SLUG) >= min`), sinon 403
/// `{"detail":"Rôle insuffisant. Requis: <nom>, Actuel: <rôle>"}`
/// (parité auth.py:848-853). Porte le payload décodé
/// ([`RoleGuard::payload`]) — une seule validation par requête.
pub struct RoleGuard {
    min: RoleLevel,
    payload: TokenPayload,
}
impl RoleGuard {
    /// Payload du token validé (le garde SERT de source de vérité : ne pas
    /// ajouter `HubUser` dans le même handler, cela validerait deux fois).
    pub fn payload(&self) -> &TokenPayload {
        &self.payload
    }

    /// Niveau minimal exigé (introspection/diagnostic).
    pub fn min(&self) -> RoleLevel {
        self.min
    }
}

impl<S> FromRequestParts<S> for RoleGuard
where
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let requirement = *parts.extensions.get::<RoleRequirement>().ok_or_else(|| {
            auth_rejection(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Route gated sans Extension(require_role(min)) — fail-closed",
            )
        })?;
        let HubUser { user } = HubUser::from_request_parts(parts, state)
            .await
            .map_err(|response| response)?;
        let auth = parts
            .extensions
            .get::<Arc<HubAuth>>()
            .expect("HubUser a validé : Arc<HubAuth> présent");
        let app_slug = &auth.config.app_slug;
        let user_level = user.get_app_role_level(app_slug);
        if user_level < requirement.min.level() {
            let role_name = user.get_app_role(app_slug).unwrap_or("aucun");
            warn!(
                "⛔ Rôle insuffisant pour {} sur {app_slug} : requis ≥ {}, actuel: {role_name}",
                user.sub,
                requirement.min.level()
            );
            return Err(auth_rejection(
                StatusCode::FORBIDDEN,
                &format!(
                    "Rôle insuffisant. Requis: {}, Actuel: {role_name}",
                    requirement.min.gate_name()
                ),
            ));
        }
        Ok(RoleGuard {
            min: requirement.min,
            payload: user,
        })
    }
}

/// Exigence service account produite par [`require_service_account`] — à
/// poser en `Extension` de route (même pattern que [`require_role`]), lue
/// par l'extracteur [`ServiceAccountGuard`].
#[derive(Debug, Clone, Copy)]
pub struct ServiceRequirement;

/// Exige un service account (M2M) — parité `require_service_account`
/// (auth.py:939-956) : endpoints inter-services. Usage :
/// `get(h).route_layer(Extension(require_service_account()))`.
pub fn require_service_account() -> ServiceRequirement {
    ServiceRequirement
}

/// Garde de route service-only : token valide + [`TokenPayload::
/// is_service_account`], sinon 403 `{"detail":"Accès réservé aux service
/// accounts"}` (shape auth.py:947-951). Porte le payload décodé.
pub struct ServiceAccountGuard {
    payload: TokenPayload,
}

impl ServiceAccountGuard {
    /// Payload du token validé (une seule validation par requête).
    pub fn payload(&self) -> &TokenPayload {
        &self.payload
    }
}

impl<S> FromRequestParts<S> for ServiceAccountGuard
where
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        parts
            .extensions
            .get::<ServiceRequirement>()
            .ok_or_else(|| {
                auth_rejection(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Route gated sans Extension(require_service_account()) — fail-closed",
                )
            })?;
        let HubUser { user } = HubUser::from_request_parts(parts, state).await?;
        if !user.is_service_account() {
            warn!(
                "⛔ {} n'est pas un service account — accès service-only refusé",
                user.sub
            );
            return Err(auth_rejection(
                StatusCode::FORBIDDEN,
                "Accès réservé aux service accounts",
            ));
        }
        Ok(ServiceAccountGuard { payload: user })
    }
}

// ---------------------------------------------------------------------------
// Tests unitaires — logique pure (reconnexion, shapes sans réseau)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use super::*;
    use crate::registry::MockClock;

    fn test_auth(clock: Arc<dyn Clock>) -> HubAuth {
        let config = Arc::new(Config::from_map(&BTreeMap::from([(
            "APP_SLUG".to_string(),
            "mon-app".to_string(),
        )])));
        HubAuth::new(config).with_clock(clock)
    }

    #[test]
    fn test_reconnect_cooldown_then_allowed() {
        let clock = Arc::new(MockClock::new(
            DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
        ));
        let auth = test_auth(clock.clone());

        // Hub « joignable » → schedule no-op, compteur intact.
        auth.lock_state().hub_reachable = false;
        assert!(auth.can_attempt_reconnect());

        // Première tentative → cooldown 10 s actif.
        {
            let mut rc = auth.lock_reconnect();
            rc.last_attempt = Some(clock.now_utc_inherent());
        }
        assert!(!auth.can_attempt_reconnect(), "cooldown 10s actif");
        clock.advance(Duration::from_secs(RECONNECT_COOLDOWN_SECONDS as u64));
        assert!(auth.can_attempt_reconnect(), "cooldown écoulé");
    }

    #[test]
    fn test_reconnect_backoff_after_max_attempts() {
        let clock = Arc::new(MockClock::new(
            DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
        ));
        let auth = test_auth(clock.clone());
        {
            let mut rc = auth.lock_reconnect();
            rc.attempt_count = MAX_RECONNECT_ATTEMPTS;
            rc.blocked_until = Some(clock.now_utc_inherent() + Duration::from_secs(60));
        }
        assert!(!auth.can_attempt_reconnect(), "backoff 60s actif");
        clock.advance(Duration::from_secs(RECONNECT_BACKOFF_SECONDS as u64));
        assert!(
            auth.can_attempt_reconnect(),
            "backoff écoulé → compteur remis"
        );
        assert_eq!(auth.lock_reconnect().attempt_count, 0);
    }

    #[test]
    fn test_validation_exp_only_no_aud_no_iss() {
        // Parité auth.py:499-504 : aud/iss non requis, exp vérifiée, exp non
        // obligatoire (défauts PyJWT).
        let validation = HubAuth::build_validation();
        assert_eq!(validation.algorithms, vec![Algorithm::RS256]);
        assert!(validation.validate_exp);
        assert!(!validation.validate_aud);
        assert_eq!(validation.leeway, 0);
        assert!(validation.required_spec_claims.is_empty());
        assert!(validation.iss.is_none());
        assert!(validation.aud.is_none());
    }
}
