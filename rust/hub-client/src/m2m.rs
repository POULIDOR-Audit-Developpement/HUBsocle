// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

//! M2M — mint client_credentials, appels au Hub, discovery, garantie outbox.
//!
//! Parité stricte avec `hub_socle/hub_client.py` (partie M2M) :
//! - `POST /api/auth/token` (form `client_credentials`), cache token marge
//!   2 min / fallback d'expiration 28 min ;
//! - 401 → resync (cooldown 30 s, via le resync gardé de `M2M` qui délègue à
//!   `Registry::auto_resync_detailed`) + retry
//!   backoff `2^n` (1/2/4 s), max [`MAX_RESYNC_ATTEMPTS`] ;
//! - coupe-circuit de l'impasse 401 (identifiants en mémoire mais refusées :
//!   jeton 401, puis ré-inscription refusée, ignorée, impossible ou en échec) :
//!   cooldown [`M2M_401_BACKOFF_STEPS_S`] (15 s → 1 800 s en plafond, gigue
//!   ± 20 % via [`Clock::jitter_factor`]), compteur d'échecs remis à zéro au
//!   premier mint 200 ; un seul `ERROR` par épisode — il dit la cause réelle
//!   du resync et le délai armé — puis `DEBUG` ([`M2M::dead_end_logged`]).
//!   Conclusion unique d'un resync en échec, qu'il conclue un jeton refusé
//!   ([`M2M::get_token`]) ou un appel applicatif refusé (`call_hub_endpoint`,
//!   `call_discovered_service`) : le coupe-circuit s'arme une seule fois et
//!   [`M2mError::CooldownUntil`] est rendu dès qu'un cooldown est armé ; sous
//!   cooldown déjà actif, ni strike ni nouvel `ERROR` ; toute voie de resync
//!   passe le coupe-circuit (`M2M::auto_resync_attempt`). Sur un 401 d'appel,
//!   seul un resync TENTÉ et en échec conclut : un resync ignoré (throttle de
//!   30 s, cooldown déjà armé) ne prouve rien sur les identifiants — rien
//!   n'est armé, le prochain mint décide ;
//! - course adoption / récupération en vol : un AUTRE secret arrive en
//!   mémoire pendant le resync d'un 401 (fichier partagé adopté par la veille
//!   ou un appel concurrent) — l'échec qui arrive ensuite ne conclut pas
//!   l'impasse : ni armement, ni `m2m_unavailable`, ni épisode journalisé ;
//!   l'appel suivant repart des identifiants en mémoire (parité
//!   `_replaced_during_resync`). Une mémoire purgée (voie 404) n'est pas une
//!   adoption : l'impasse y est conclue comme les autres ;
//! - relecture locale du fichier partagé
//!   ([`M2M::adopt_shared_credentials_if_changed`]) : sans réseau, JAMAIS
//!   throttlée — à chaque tick de [`M2M::wait_until_ready`], puis par la
//!   veille [`M2M::watch_shared_credentials`] une fois le canal établi, et
//!   dans la garde du cooldown de [`M2M::get_token`] ; une réparation poussée
//!   par le Hub est adoptée en 15 s et lève le coupe-circuit ; la veille
//!   retente le mint à l'échéance de chaque palier tant que le canal est
//!   refusé ;
//! - 403 « Service account désactivé » (app `pending` sur Hub strict, ou SA
//!   suspendu) → credentials CONSERVÉES, aucune réinscription (le Hub
//!   répondrait 401 « Token M2M requis pour réinscrire » → perte définitive,
//!   deadlock post-approbation) + cooldown long `60·2^(n-1)` plafonné 300 s
//!   dès le premier refus (incident 09-10/11/2026), levé au premier mint 200 ;
//!   flag `m2m_unavailable` posé sur 403/401, levé sur 200 (santé véridique,
//!   cf. [`M2M::is_m2m_unavailable`]) ;
//! - [`M2M::wait_until_ready`] : boucle de re-sonde (parité
//!   `hub_reconnection_loop`) — retente le mint jusqu'au premier 200, à
//!   cadence constante [`M2M_REPROBE_INTERVAL_S`] (15 s, parité de
//!   `attempt = 0 if is_registered`) ; renvoie `(token, recovered)` pour que
//!   l'appelant rejoue l'état déclaré après un refus (parité
//!   `sync_declared_state`) ; mint et attente abandonnés dès l'arrêt ;
//! - `call_hub_endpoint` : ordre d'authentification token explicite >
//!   `user_token_context` (équivalent ContextVar `HUB_USER_TOKEN`) > M2M ;
//!   5xx/erreur réseau → outbox pour les écritures uniquement (GET exclus) ;
//! - `discover` : `GET /api/apps/discover` + `X-Slug`, cache TTL 60 s, clés
//!   acceptées `shared_services`|`services`|`apps` ;
//! - `call_discovered_service` : `Authorization` + `X-Slug: <service_slug>`,
//!   garantie outbox JSON-only sur les 5xx/erreurs réseau des écritures.
//!
//! Le token n'est JAMAIS loggé (convention parc).

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use tracing::{debug, error, info, warn};

use crate::config::Config;
use crate::registry::{Clock, Registry, ResyncOutcome, SystemClock, TOKEN_CACHE_MARGIN_MINUTES};

pub use crate::registry::parse_expires_at;

// ---------------------------------------------------------------------------
// Constantes de parité (copiées du socle, verbatim)
// ---------------------------------------------------------------------------

/// Nombre max de tentatives de resync automatique — parité `MAX_RESYNC_ATTEMPTS`.
pub const MAX_RESYNC_ATTEMPTS: u32 = 3;

/// Cooldown M2M après 403 SA désactivé (incident 09-10/11/2026) : base 60 s,
/// plafond 300 s — `60·2^(strikes-1)` entre cycles applicatifs (60, 120, 240,
/// puis 300). Levé au premier mint 200.
///
/// Plafond à 300 s : une app restée `pending` toute la nuit atteignait
/// l'ancien plafond (30 min) en 30 min de refus, et ne se rétablissait alors
/// au plus que 30 min après l'approbation. À 300 s, le rétablissement suit
/// l'approbation de ≤ 300 s (cooldown) + 15 s ([`M2M_REPROBE_INTERVAL_S`]) ;
/// soit 1 mint / 5 min par app en attente — très en-deçà du rate-limit Hub
/// (20 mint/min par `client_id`).
pub const M2M_403_COOLDOWN_BASE_S: u64 = 60;
pub const M2M_403_COOLDOWN_MAX_S: u64 = 300;

/// Paliers (s) du coupe-circuit de l'impasse M2M — jeton 401 puis
/// ré-inscription refusée (401 « Token M2M requis pour réinscrire cette
/// application ») — parité `_M2M_401_BACKOFF_STEPS_S` : 15, 30, 60, 120,
/// 300, 600, 1 200 s, puis 1 800 s en plafond, avec gigue ± 20 %
/// ([`Clock::jitter_factor`]). Sans lui, le chemin « identifiants en mémoire
/// mais refusées » martelait 2 mints + 1 ré-inscription toutes les 15 s
/// (incident du 06/12/2026 : 3 804 erreurs 401 sur une seule app).
pub const M2M_401_BACKOFF_STEPS_S: [u64; 8] = [15, 30, 60, 120, 300, 600, 1200, 1800];

/// Cadence de re-sonde M2M ([`M2M::wait_until_ready`] et la veille
/// [`M2M::watch_shared_credentials`], parité `hub_reconnection_loop`) : pour
/// une app enregistrée, la boucle Python fait
/// `attempt = 0 if hub_client.is_registered` → palier minimal constant
/// (`_BACKOFF_STEPS[0]` = 15 s), sans montée en palier. Aucun appel réseau
/// pendant un cooldown : [`M2M::get_token`] répond `CooldownUntil` sans
/// requête. Indépendante du cooldown 403 ([`cooldown_seconds`]).
pub const M2M_REPROBE_INTERVAL_S: u64 = 15;

/// Durée de cache des services découverts (secondes) — parité
/// `DISCOVERED_SERVICES_CACHE_TTL`.
pub const DISCOVERED_SERVICES_CACHE_TTL_SECONDS: i64 = 60;

/// `min(300, 60·2^(strikes-1))` — strikes ≥ 1. Parité du calcul du cooldown
/// 403 (unit-testé pour le plafond).
pub(crate) fn cooldown_seconds(strikes: u32) -> u64 {
    let exponent = strikes.saturating_sub(1).min(63);
    M2M_403_COOLDOWN_BASE_S
        .saturating_mul(1u64 << exponent)
        .min(M2M_403_COOLDOWN_MAX_S)
}

/// Palier (s) du coupe-circuit 401 pour le `strikes`-ième échec consécutif —
/// parité `_M2M_401_BACKOFF_STEPS_S[min(strikes - 1, 7)]` (strikes ≥ 1 ;
/// 0 → palier 1). La gigue est appliquée par l'appelant via
/// [`Clock::jitter_factor`].
pub(crate) fn dead_end_cooldown_seconds(strikes: u32) -> u64 {
    M2M_401_BACKOFF_STEPS_S[strikes.saturating_sub(1).min(7) as usize]
}

/// Cause de l'échec d'un resync, pour le journal d'épisode — libellés de
/// parité stricte du socle Python (`_RESYNC_CAUSES`), insérés dans « jeton
/// M2M refusé (401), <cause> ; nouvelle tentative dans Ns ». N'a de sens que
/// pour une issue en échec (jamais [`ResyncOutcome::Recovered`]).
pub(crate) fn resync_cause(outcome: ResyncOutcome) -> String {
    match outcome {
        ResyncOutcome::Refused => {
            "ré-inscription refusée par le Hub : identifiants M2M orphelins".to_string()
        }
        ResyncOutcome::Throttled => {
            "ré-inscription ignorée (dernière tentative il y a moins de 30 s)".to_string()
        }
        ResyncOutcome::Unreachable => {
            "ré-inscription impossible (Hub injoignable ou erreur réseau)".to_string()
        }
        ResyncOutcome::Failed => "ré-inscription en échec (statut inattendu du Hub)".to_string(),
        ResyncOutcome::Recovered => "ré-inscription réussie".to_string(),
    }
}

/// Message du journal d'épisode : « jeton M2M refusé (401), <cause> ;
/// nouvelle tentative dans Ns » — même forme que le socle Python.
pub(crate) fn dead_end_message(cause: &str, delay_s: u64) -> String {
    format!(
        "❌ Resync échoué — jeton M2M refusé (401), {cause} ; \
         nouvelle tentative dans {delay_s}s"
    )
}

/// Erreur rendue par un mint qui conclut une impasse : l'échéance du cooldown
/// armé ([`M2mError::CooldownUntil`]), ou [`M2mError::ResyncFailed`] quand
/// aucun cooldown n'est armé — le resync a perdu la course contre une
/// adoption, l'appel suivant repart des identifiants en mémoire.
pub(crate) fn to_resync_error(until: Option<DateTime<Utc>>) -> M2mError {
    match until {
        Some(until) => M2mError::CooldownUntil { until },
        None => M2mError::ResyncFailed(REPLACED_DURING_RESYNC.to_string()),
    }
}

// ---------------------------------------------------------------------------
// Erreurs
// ---------------------------------------------------------------------------

#[derive(Debug, thiserror::Error)]
pub enum M2mError {
    #[error("app non enregistrée : {0}")]
    NotRegistered(String),
    /// Cooldown M2M actif (403 SA désactivé, ou impasse 401) : aucun appel
    /// réseau de jeton ni de ré-inscription jusqu'à `until`. Rendu par tout
    /// appel qui conclut une impasse — jeton 401 ou appel applicatif 401 dont
    /// le resync a été refusé, ignoré, impossible ou en échec : le coupe-circuit
    /// armé est la cause première de l'échec des prochains appels.
    #[error("cooldown M2M actif jusqu'à {until}")]
    CooldownUntil { until: DateTime<Utc> },
    #[error("token M2M refusé : HTTP {status}")]
    TokenRejected { status: u16 },
    /// Resync SANS récupération et sans cooldown armé par l'appel — `0` dit
    /// pourquoi : « identifiants remplacés pendant le resync » (course
    /// adoption / récupération en vol : l'échec ne concernait plus les
    /// identifiants en mémoire, l'appel suivant repart des nouveaux), ou
    /// « resync ignoré après un 401 d'appel » (throttle de 30 s : rien à
    /// conclure). Dès qu'un cooldown est armé, c'est
    /// [`M2mError::CooldownUntil`] qui est rendu.
    #[error("resync impossible : {0}")]
    ResyncFailed(String),
    /// Plus jamais rendu : la branche « max tentatives de resync » conclut
    /// l'impasse (coupe-circuit armé) et rend [`M2mError::CooldownUntil`].
    /// Variante conservée pour ne pas retirer un membre public de la caisse.
    #[error("max tentatives de resync atteint ({0})")]
    MaxResyncAttempts(u32),
    #[error("hub injoignable : {0}")]
    HubUnreachable(String),
    #[error("réponse invalide : {0}")]
    InvalidResponse(String),
    #[error("arrêt demandé (shutdown)")]
    Shutdown,
    #[error("service '{0}' introuvable ou sans api_url")]
    ServiceNotFound(String),
    #[error("service '{slug}' : HTTP {status}")]
    ServiceError { slug: String, status: u16 },
    #[error("erreur réseau : {0}")]
    Network(String),
}

/// Alias de résultat du module (signatures pinées `Result<T>`).
pub type Result<T> = std::result::Result<T, M2mError>;

/// Motif d'abandon d'un appel applicatif quand le resync de son 401 a perdu
/// la course contre une adoption : l'échec ne concernait plus les
/// identifiants en mémoire, aucun cooldown n'est armé.
const REPLACED_DURING_RESYNC: &str = "identifiants remplacés pendant le resync";

/// Motif d'abandon d'un appel applicatif quand le resync de son 401 a été
/// ignoré (throttle de 30 s) et qu'aucun cooldown M2M n'est armé : rien à
/// conclure, le prochain mint décide.
const RESYNC_IGNORED_FOR_CALL: &str = "resync ignoré après un 401 d'appel (throttle de 30 s)";

/// Abandon d'un appel applicatif dont le resync n'a pas récupéré les
/// identifiants.
enum CallAbandon {
    /// Un cooldown est armé (conclusion de l'impasse) — ou déjà actif : son
    /// échéance est rendue à l'appelant ([`M2mError::CooldownUntil`]).
    Cooldown(DateTime<Utc>),
    /// Aucun cooldown armé : l'appelant rend [`M2mError::ResyncFailed`] avec
    /// ce motif (course perdue contre une adoption, resync ignoré).
    WithoutCooldown(&'static str),
}

// ---------------------------------------------------------------------------
// Garantie outbox (implémentée par l'outbox Task 7 ; mock en test)
// ---------------------------------------------------------------------------

/// Sink de garantie de livraison : file d'attente persistante rejouée par le
/// worker outbox. `max_retries` : 10 par défaut côté socle.
#[async_trait]
pub trait GuaranteeSink: Send + Sync {
    // Paramètres en parité un à un avec la méthode enqueue du socle Python.
    // Trait public : regrouper ces arguments en struct serait une rupture
    // d'API pour tout code qui l'implémente — dérogation locale au garde-fou.
    #[allow(clippy::too_many_arguments)]
    async fn enqueue(
        &self,
        target_url: String,
        method: String,
        headers: Option<Value>,
        payload: Option<Value>,
        target_slug: Option<String>,
        auth_context: Option<Value>,
        max_retries: i32,
    ) -> i64;
}

/// Retry max par défaut d'un message outbox — parité `max_retries=10`.
pub const OUTBOX_DEFAULT_MAX_RETRIES: i32 = 10;

/// Fournisseur d'authentification de livraison outbox — parité du callback
/// `_outbox_auth_provider` (app.py) : régénère un token M2M frais AU MOMENT
/// de la livraison (le token stocké dans le message serait expiré).
/// Headers = `{"Authorization": "Bearer …", "X-Slug": <slug cible>}` ;
/// `None` = token indisponible (livraison sans en-têtes d'auth — parité du
/// dict vide `{}` Python). Le token n'est jamais loggé (convention parc).
#[async_trait]
pub trait AuthProvider: Send + Sync {
    async fn headers(&self, target_slug: Option<&str>) -> Option<Value>;
}

// ---------------------------------------------------------------------------
// Piggyback utilisateur — équivalent ContextVar `HUB_USER_TOKEN`
// ---------------------------------------------------------------------------

/// Storage par tâche (granularité = task tokio, comme une `ContextVar` asyncio
/// par Task Python). Fallback thread-local hors runtime tokio.
enum TokenScope {
    Task(tokio::task::Id),
    Thread,
}

fn task_tokens() -> &'static Mutex<HashMap<tokio::task::Id, Option<String>>> {
    static TASK_TOKENS: OnceLock<Mutex<HashMap<tokio::task::Id, Option<String>>>> = OnceLock::new();
    TASK_TOKENS.get_or_init(|| Mutex::new(HashMap::new()))
}

thread_local! {
    static THREAD_TOKEN: RefCell<Option<String>> = const { RefCell::new(None) };
}

fn lock_task_tokens() -> MutexGuard<'static, HashMap<tokio::task::Id, Option<String>>> {
    task_tokens()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Token utilisateur courant : tâche tokio active, sinon thread courant.
pub(crate) fn current_user_token() -> Option<String> {
    match tokio::task::try_id() {
        Some(id) => lock_task_tokens().get(&id).cloned().flatten(),
        None => THREAD_TOKEN.with(|cell| cell.borrow().clone()),
    }
}

/// Garde RAII du piggyback utilisateur. Création = pose du token pour la tâche
/// courante ; drop = restauration de la valeur précédente (set → reset,
/// parité `user_token_context`). Le token n'est jamais loggé.
pub struct UserTokenGuard {
    scope: TokenScope,
    previous: Option<String>,
}

impl Drop for UserTokenGuard {
    fn drop(&mut self) {
        match &self.scope {
            TokenScope::Task(id) => {
                // Équivalent ContextVar.reset : restaure la valeur précédente
                // (review I3 — `remove` systématique perdait le token externe
                // lors d'un nesting dans la même tâche). `previous = None`
                // signifie « aucun contexte avant ce guard » → entrée retirée.
                let mut tokens = lock_task_tokens();
                match self.previous.clone() {
                    Some(previous) => {
                        tokens.insert(*id, Some(previous));
                    }
                    None => {
                        tokens.remove(id);
                    }
                }
            }
            TokenScope::Thread => {
                THREAD_TOKEN.with(|cell| *cell.borrow_mut() = self.previous.clone());
            }
        }
    }
}

/// Expose `token` comme token utilisateur pour la tâche courante. Usage :
///
/// ```
/// let token = "jwt-utilisateur";
/// let guard = hub_client::m2m::user_token_context(Some(token.to_string()));
/// // … appels call_hub_endpoint : auth = token utilisateur
/// drop(guard); // reset (repli M2M)
/// ```
pub fn user_token_context(token: Option<String>) -> UserTokenGuard {
    match tokio::task::try_id() {
        Some(id) => {
            let previous = lock_task_tokens().insert(id, token).flatten();
            UserTokenGuard {
                scope: TokenScope::Task(id),
                previous,
            }
        }
        None => {
            let previous =
                THREAD_TOKEN.with(|cell| std::mem::replace(&mut *cell.borrow_mut(), token));
            UserTokenGuard {
                scope: TokenScope::Thread,
                previous,
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Discovery — services partagés
// ---------------------------------------------------------------------------

pub mod registry_discovery {
    //! Services découverts via `GET /api/apps/discover` (mode IS_SHARED).
    //! Parité `DiscoveredService` (hub_client.py).

    use serde_json::Value;

    /// Service partagé découvert via le Hub.
    #[derive(Debug, Clone, Default, PartialEq)]
    pub struct Service {
        pub slug: String,
        pub name: String,
        pub api_url: String,
        pub description: Option<String>,
        // Informations réseau
        pub ip: Option<String>,
        pub api_port: Option<u16>,
        pub frontend_port: Option<u16>,
        pub frontend_url: Option<String>,
        // Métadonnées
        pub version: Option<String>,
        pub registered_at: Option<String>,
        pub last_seen: Option<String>,
        // Statut détaillé
        pub is_healthy: bool,
        pub is_shared: bool,
        /// ex: "online", "offline", "degraded"
        pub status: Option<String>,
    }

    /// Parse une entrée du tableau discovery. `None` si le slug manque
    /// (parité : `if slug:` — entrées sans slug ignorées).
    pub fn service_from_json(svc: &Value) -> Option<Service> {
        let slug = svc.get("slug").and_then(Value::as_str).unwrap_or_default();
        if slug.is_empty() {
            return None;
        }
        let is_healthy = svc
            .get("is_healthy")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        Some(Service {
            slug: slug.to_string(),
            name: svc
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(slug)
                .to_string(),
            api_url: svc
                .get("api_url")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            description: svc
                .get("description")
                .and_then(Value::as_str)
                .map(|v| v.to_string()),
            ip: svc.get("ip").and_then(Value::as_str).map(|v| v.to_string()),
            api_port: opt_u16(svc.get("api_port")),
            frontend_port: opt_u16(svc.get("frontend_port")),
            frontend_url: svc
                .get("frontend_url")
                .and_then(Value::as_str)
                .map(|v| v.to_string()),
            version: svc
                .get("version")
                .and_then(Value::as_str)
                .map(|v| v.to_string()),
            registered_at: svc
                .get("registered_at")
                .and_then(Value::as_str)
                .map(|v| v.to_string()),
            last_seen: svc
                .get("last_seen")
                .and_then(Value::as_str)
                .map(|v| v.to_string()),
            is_healthy,
            is_shared: svc
                .get("is_shared")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            // Défaut parité : "online" si sain, sinon "offline".
            status: svc
                .get("status")
                .and_then(Value::as_str)
                .map(|v| v.to_string())
                .or_else(|| Some(if is_healthy { "online" } else { "offline" }.to_string())),
        })
    }

    fn opt_u16(value: Option<&Value>) -> Option<u16> {
        value
            .and_then(Value::as_u64)
            .and_then(|v| u16::try_from(v).ok())
    }
}

pub use registry_discovery::Service;

// ---------------------------------------------------------------------------
// Réponse + format
// ---------------------------------------------------------------------------

/// Format de retour d'un appel service découvert. Parité `response_format`
/// ("json" défaut ; "bytes" pour les binaires ; le mode "stream" Python n'a
/// pas d'équivalent ici — garantie outbox JSON-only conservée).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponseFormat {
    Json,
    Bytes,
}

/// Réponse d'un appel service découvert.
#[derive(Debug, Clone)]
pub struct Response {
    pub status: u16,
    /// Corps parsé en JSON (format `Json`) ; `None` si corps non JSON.
    pub json: Option<Value>,
    /// Corps brut (format `Bytes`).
    pub bytes: Option<Vec<u8>>,
}

// ---------------------------------------------------------------------------
// Multipart sortant — sync-to-hub
// ---------------------------------------------------------------------------

/// Upload multipart vers le Hub (backup sync-to-hub) : fichier ZIP + champs
/// form de métadonnées. Parité du couple `files=`/`data=` de
/// `hub_client.call_hub_endpoint` (routes/backup.py:1240-1254).
#[derive(Debug, Clone)]
pub struct MultipartUpload {
    /// Nom du champ fichier (`"file"`).
    pub file_field: String,
    /// Nom de fichier transporté (`backup_<id>.zip`).
    pub file_name: String,
    /// Type MIME du fichier (`application/zip`).
    pub file_content_type: String,
    /// Contenu binaire du fichier.
    pub file_bytes: Vec<u8>,
    /// Champs form simples (backup_id, app_version, checksum, …).
    pub fields: Vec<(String, String)>,
}

// ---------------------------------------------------------------------------
// M2M
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct TokenState {
    access_token: String,
    expires_at: DateTime<Utc>,
}

pub struct M2M {
    config: Arc<Config>,
    registry: Arc<Registry>,
    /// Sink de garantie (posé via [`M2M::with_sink`] builder ou
    /// [`M2M::set_sink`] pour l'assemblage Task 8). Stockage fort assumé :
    /// le cycle AppState (M2M → outbox → M2M comme [`AuthProvider`]) est la
    /// parité exacte des singletons Python immortels (`hub_client` ↔
    /// `outbox_service.set_auth_provider`) — les deux vivent tout le process.
    sink: Mutex<Option<Arc<dyn GuaranteeSink>>>,
    clock: Arc<dyn Clock>,
    http: reqwest::Client,
    token: Mutex<Option<TokenState>>,
    /// Cooldown M2M (403 SA désactivé, ou impasse 401) : None = pas de
    /// cooldown ; sinon date UTC jusqu'à laquelle on ne tente NI mint NI
    /// resync (aucun appel réseau) — parité `_m2m_cooldown_until`. Un seul
    /// cooldown pour les deux motifs, deux compteurs (`m2m_403_strikes`,
    /// `m2m_401_strikes`), tous remis à zéro au premier mint 200.
    cooldown_until: Mutex<Option<DateTime<Utc>>>,
    m2m_403_strikes: AtomicU32,
    /// Échecs consécutifs de l'impasse 401 (jeton 401 puis ré-inscription
    /// refusée) — parité `_m2m_401_strikes`. Compteur distinct de
    /// `m2m_403_strikes` pour un cooldown (`cooldown_until`) partagé ; remis à
    /// zéro au premier mint 200.
    m2m_401_strikes: AtomicU32,
    /// Un seul `ERROR` par épisode d'impasse, puis `DEBUG` — parité
    /// `_dead_end_logged`. Réarmé (faux) au premier mint 200 et à l'adoption.
    dead_end_logged: AtomicBool,
    /// Canal M2M indisponible : posé sur mint refusé (403/401), levé au mint
    /// 200 — lu par la santé (`hub_connected` véridique).
    m2m_unavailable: AtomicBool,
    /// Cache discovery : (fetched_at, services).
    discovered: Mutex<Option<(DateTime<Utc>, Vec<Service>)>>,
}

impl M2M {
    pub fn new(config: Arc<Config>, registry: Arc<Registry>) -> M2M {
        M2M {
            config,
            registry,
            sink: Mutex::new(None),
            clock: Arc::new(SystemClock),
            http: build_http_client(),
            token: Mutex::new(None),
            cooldown_until: Mutex::new(None),
            m2m_403_strikes: AtomicU32::new(0),
            m2m_401_strikes: AtomicU32::new(0),
            dead_end_logged: AtomicBool::new(false),
            m2m_unavailable: AtomicBool::new(false),
            discovered: Mutex::new(None),
        }
    }

    fn lock_sink(&self) -> MutexGuard<'_, Option<Arc<dyn GuaranteeSink>>> {
        self.sink
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Branche le sink de garantie (outbox Task 7). Sans sink, les 5xx/erreurs
    /// réseau d'écritures sont journalisés mais non rejouables.
    pub fn with_sink(self, sink: Arc<dyn GuaranteeSink>) -> M2M {
        *self.lock_sink() = Some(sink);
        self
    }

    /// Variante setter pour l'assemblage [`crate::state::AppState`] : le
    /// outbox dépend de M2M (AuthProvider) et M2M du outbox (sink) — le
    /// builder `with_sink` ne peut pas résoudre ce cycle en une expression.
    pub fn set_sink(&self, sink: Arc<dyn GuaranteeSink>) {
        *self.lock_sink() = Some(sink);
    }

    /// Clone du sink branché (`None` = absent).
    fn sink_upgraded(&self) -> Option<Arc<dyn GuaranteeSink>> {
        self.lock_sink().clone()
    }

    /// Injection de l'horloge (tests : cooldowns sans sleep réel).
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> M2M {
        self.clock = clock;
        self
    }

    /// Canal M2M indisponible (dernier mint refusé en 403/401) — parité
    /// `is_m2m_unavailable` : la santé ne doit pas se dire « connectée » au
    /// Hub tant que le mint n'est pas revenu en 200.
    pub fn is_m2m_unavailable(&self) -> bool {
        self.m2m_unavailable.load(Ordering::Relaxed)
    }

    /// L'épisode d'impasse courant a déjà été journalisé en `ERROR` (les
    /// répétitions passent en `DEBUG`) — parité `_dead_end_logged`. Faux
    /// jusqu'au premier échec, et réarmé au premier mint 200 comme à
    /// l'adoption du fichier partagé.
    pub fn dead_end_logged(&self) -> bool {
        self.dead_end_logged.load(Ordering::SeqCst)
    }

    fn lock_token(&self) -> MutexGuard<'_, Option<TokenState>> {
        self.token
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_cooldown(&self) -> MutexGuard<'_, Option<DateTime<Utc>>> {
        self.cooldown_until
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_discovered(&self) -> MutexGuard<'_, Option<(DateTime<Utc>, Vec<Service>)>> {
        self.discovered
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn invalidate_token_cache(&self) {
        *self.lock_token() = None;
    }

    /// Arme le coupe-circuit de l'impasse 401 : un échec consécutif de plus,
    /// et le cooldown partagé (401/403) repoussé au palier de ce compte —
    /// [`dead_end_cooldown_seconds`] × gigue de l'horloge (± 20 % en
    /// production, neutre sur `MockClock`). Aucun appel réseau (jeton,
    /// ré-inscription) jusqu'à l'échéance rendue ; la relecture locale du
    /// fichier partagé, elle, n'est jamais throttlée. Rend l'échéance et le
    /// délai armé (secondes, gigue comprise), pour le journal de l'appelant
    /// — parité `_arm_dead_end`.
    fn arm_dead_end(&self) -> (DateTime<Utc>, u64) {
        let strikes = self.m2m_401_strikes.fetch_add(1, Ordering::SeqCst) + 1;
        let cooldown_s = dead_end_cooldown_seconds(strikes);
        let cooldown_ms = (cooldown_s as f64 * self.clock.jitter_factor() * 1000.0).round() as i64;
        let until = self.clock.now_utc() + chrono::Duration::milliseconds(cooldown_ms);
        *self.lock_cooldown() = Some(until);
        (until, (cooldown_ms as f64 / 1000.0).round() as u64)
    }

    /// Secret M2M tenu en mémoire (`None` : mémoire vide) — parité
    /// `_secret_in_memory`.
    fn secret_in_memory(&self) -> Option<String> {
        self.registry
            .credentials()
            .map(|credentials| credentials.client_secret)
    }

    /// Vrai si un AUTRE secret est en mémoire depuis `secret_before` — parité
    /// `_replaced_during_resync`. Course adoption / récupération en vol :
    /// pendant un mint ou un resync en cours (appel réseau), le tick de la
    /// veille ou la relecture en cooldown adopte un fichier corrigé. L'échec
    /// qui arrive ensuite porte sur des identifiants qui ne sont plus ceux
    /// en mémoire : il ne conclut pas l'impasse — ni armement, ni journal
    /// d'épisode. L'appel suivant minte avec les nouveaux identifiants (même
    /// critère que l'adoption : le secret).
    ///
    /// Une mémoire VIDÉE n'est pas une adoption : la voie 404 (application
    /// disparue du Hub) vide la mémoire puis tente de réinscrire ; si cette
    /// ré-inscription échoue, l'impasse est conclue comme les autres.
    fn replaced_during_resync(&self, secret_before: Option<&str>) -> bool {
        let Some(secret_now) = self.secret_in_memory() else {
            return false;
        };
        if Some(secret_now.as_str()) == secret_before {
            return false;
        }
        debug!(
            "🔁 Identifiants M2M remplacés pendant la récupération — l'échec reçu \
             ne concerne plus ceux en mémoire : pas d'armement, le prochain appel \
             mint avec les nouveaux identifiants"
        );
        true
    }

    /// Resync automatique gardé par le coupe-circuit — parité `_auto_resync`
    /// doté de son garde-fou : [`ResyncOutcome::Throttled`] sans aucun appel
    /// réseau tant que le cooldown (401/403) est actif ; sinon délègue à
    /// [`Registry::auto_resync_detailed`] (le throttle de 30 s y est appliqué).
    /// Couvre aussi les voies de resync des appels (`call_hub_endpoint`,
    /// `call_discovered_service`) : c'est la seule porte de resync de `M2M`.
    async fn auto_resync_attempt(&self) -> ResyncOutcome {
        // Copie de l'échéance : le garde du mutex est libéré avant tout `await`.
        let cooldown_until = *self.lock_cooldown();
        if let Some(until) = cooldown_until {
            if self.clock.now_utc() < until {
                debug!("⏸️ Resync ignoré (cooldown M2M actif jusqu'à {until})");
                return ResyncOutcome::Throttled;
            }
        }
        self.registry.auto_resync_detailed().await
    }

    /// Resync d'un 401 d'appel (JSON, multipart, service découvert), gardé
    /// par le coupe-circuit. `Ok(())` : récupéré, l'appelant rejoue son appel.
    /// `Err(abandon)` : l'appel est abandonné, cf. [`CallAbandon`].
    ///
    /// Un 401 d'appel ne prouve rien sur les identifiants M2M (jeton
    /// utilisateur en piggyback, jeton refusé par un pair) : seul un resync
    /// TENTÉ et en échec conclut l'impasse ([`M2M::conclude_dead_end`]) ; le
    /// mint reste l'autorité.
    async fn resync_for_call(&self) -> std::result::Result<(), CallAbandon> {
        let secret_before = self.secret_in_memory();
        let outcome = self.auto_resync_attempt().await;
        if outcome == ResyncOutcome::Recovered {
            return Ok(());
        }
        // Resync ignoré — throttle de 30 s, ou cooldown M2M déjà armé : rien
        // à conclure, le prochain mint décide. Un resync ignoré n'apprend
        // rien sur les identifiants ; armer couperait le canal M2M à tort.
        // La course contre une adoption passe avant (même ordre que le socle).
        if outcome == ResyncOutcome::Throttled {
            if self.replaced_during_resync(secret_before.as_deref()) {
                return Err(CallAbandon::WithoutCooldown(REPLACED_DURING_RESYNC));
            }
            debug!(
                "⏸️ Resync ignoré après un 401 d'appel — rien à conclure, \
                 le prochain mint décide"
            );
            return Err(match self.active_cooldown(self.clock.now_utc()) {
                Some(until) => CallAbandon::Cooldown(until),
                None => CallAbandon::WithoutCooldown(RESYNC_IGNORED_FOR_CALL),
            });
        }
        // Resync tenté et en échec : conclusion unique de l'impasse.
        Err(
            match self.conclude_dead_end(&resync_cause(outcome), secret_before.as_deref()) {
                Some(until) => CallAbandon::Cooldown(until),
                None => CallAbandon::WithoutCooldown(REPLACED_DURING_RESYNC),
            },
        )
    }

    // -- conclusion d'une impasse -------------------------------------------

    /// Échéance du cooldown (401/403) s'il est actif à `now` — parité de la
    /// garde `_m2m_cooldown_until`.
    fn active_cooldown(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        // Copie de l'échéance : le garde du mutex est libéré avant tout `await`.
        let cooldown_until = *self.lock_cooldown();
        cooldown_until.filter(|until| now < *until)
    }

    /// Conclut un 401 dont le resync a été tenté et a échoué — jeton refusé
    /// (le mint fait autorité sur les identifiants) ou appel applicatif
    /// refusé : arme le coupe-circuit (un strike) et journalise l'épisode, un
    /// seul `ERROR` informatif par épisode (cause réelle du resync, délai
    /// armé). Rend l'échéance du cooldown actif, que l'appelant rend à son
    /// tour ([`M2mError::CooldownUntil`]).
    ///
    /// Deux gardes — parité `_conclude_failed_resync` :
    /// - course adoption / récupération en vol ([`M2M::replaced_during_resync`]) :
    ///   l'échec ne concerne plus les identifiants en mémoire — rien n'est
    ///   armé ni journalisé, `None` ;
    /// - cooldown déjà actif à l'issue du resync (deux appels qui concluent
    ///   ensemble, ou un 403 qui l'a posé) : ni strike, ni nouvel `ERROR` —
    ///   l'`ERROR` de l'épisode annonce toujours le délai réellement armé, et
    ///   le cooldown d'un 403 (jusqu'à 300 s) n'est pas raccourci par un
    ///   palier 401.
    ///
    /// Un resync IGNORÉ après un 401 d'appel n'arrive pas jusqu'ici : la voie
    /// applicative ne conclut que sur un resync tenté ([`M2M::resync_for_call`]).
    fn conclude_dead_end(&self, cause: &str, secret_before: Option<&str>) -> Option<DateTime<Utc>> {
        if self.replaced_during_resync(secret_before) {
            return None;
        }
        let now = self.clock.now_utc();
        if let Some(until) = self.active_cooldown(now) {
            debug!(
                "⏸️ Coupe-circuit M2M déjà armé (jusqu'à {until}) — \
                 pas de ré-armement, pas de nouvel ERROR"
            );
            return Some(until);
        }
        let (until, delay_s) = self.arm_dead_end();
        self.log_dead_end(&dead_end_message(cause, delay_s));
        self.m2m_unavailable.store(true, Ordering::Relaxed);
        Some(until)
    }

    /// Journal de l'impasse M2M — parité `_log_dead_end` : un seul `ERROR` par
    /// épisode, puis `DEBUG` tant qu'il dure ; réarmé au premier mint 200 et à
    /// l'adoption du fichier partagé. Un seul appelant, la conclusion unique
    /// de l'épisode ([`M2M::conclude_dead_end`]) : le 401 intermédiaire de la
    /// ré-inscription et l'abandon d'un appel restent en `DEBUG`. Le secret ne
    /// figure jamais ici.
    fn log_dead_end(&self, message: &str) {
        if self.dead_end_logged.swap(true, Ordering::SeqCst) {
            debug!("{message}");
        } else {
            error!("{message}");
        }
    }

    // -- relecture locale du fichier partagé --------------------------------

    /// Relecture locale du fichier partagé, sans aucun appel réseau et
    /// JAMAIS throttlée — parité `adopt_shared_credentials_if_changed`. Le
    /// coupe-circuit espace les appels réseau (jeton, ré-inscription), jamais
    /// cette relecture : une réparation poussée par le Hub (annexe A) est
    /// adoptée en un tick, quel que soit le palier.
    ///
    /// Adopte le fichier quand la mémoire est vide ou que son secret diffère :
    /// lève alors le cooldown (401/403), remet à zéro les strikes 401 et 403
    /// et le journal d'impasse, abandonne le token en cache (minté avec
    /// l'ancien secret) et rend `true` ; sinon ne touche à rien et rend
    /// `false`. `is_m2m_unavailable` est laissé tel quel : le mint suivant
    /// décide.
    pub async fn adopt_shared_credentials_if_changed(&self) -> bool {
        if !self.registry.adopt_shared_credentials_if_changed() {
            return false;
        }
        // Levée du coupe-circuit : cooldown, compteurs 401/403 et journal
        // d'impasse ; le token en cache a été minté avec l'ancien secret.
        self.invalidate_token_cache();
        *self.lock_cooldown() = None;
        self.m2m_401_strikes.store(0, Ordering::SeqCst);
        self.m2m_403_strikes.store(0, Ordering::SeqCst);
        self.dead_end_logged.store(false, Ordering::SeqCst);
        info!("🔁 Fichier partagé adopté — coupe-circuit M2M levé");
        true
    }

    fn cached_valid_token(&self) -> Option<String> {
        let state = self.lock_token();
        let cached = state.as_ref()?;
        let now = self.clock.now_utc();
        // Marge de 2 min : renouveler AVANT expiration effective.
        if now < cached.expires_at - chrono::Duration::minutes(TOKEN_CACHE_MARGIN_MINUTES) {
            Some(cached.access_token.clone())
        } else {
            None
        }
    }

    // -- mint ---------------------------------------------------------------

    /// Obtient un token M2M : cache (marge 2 min) → mint client_credentials.
    /// Gère le resync 401 (cooldown 30 s, backoff 2^n, max 3), le 403 SA
    /// désactivé (credentials conservées, AUCUNE réinscription, cooldown long
    /// borné dès le premier refus) et l'impasse 401 — jeton 401 puis
    /// ré-inscription refusée, ignorée, impossible ou en échec : coupe-circuit
    /// [`M2M_401_BACKOFF_STEPS_S`], `Err(CooldownUntil)` dès qu'il est armé.
    /// En cooldown, le fichier partagé est relu à chaque appel : un secret
    /// poussé par le Hub y est adopté sans attendre la fin du cooldown.
    ///
    /// Règle de variante : tout mint qui conclut une impasse rend
    /// [`M2mError::CooldownUntil`] avec l'échéance armée — branche « max
    /// tentatives de resync » comprise. Le coupe-circuit coupe les prochains
    /// appels réseau, il est la cause première de leur échec ; s'il est
    /// déjà actif à l'issue du resync (appel concurrent), il n'est pas
    /// ré-armé. [`M2mError::ResyncFailed`] n'est rendu que si aucun cooldown
    /// n'est armé : un autre secret est arrivé en mémoire pendant l'appel
    /// (fichier partagé adopté par la veille ou un appel concurrent). Le 401
    /// et l'échec du resync portent alors sur les identifiants d'avant —
    /// rien n'est armé, le canal n'est pas déclaré indisponible, aucun
    /// épisode n'est journalisé, et l'appel suivant repart des identifiants
    /// en mémoire.
    ///
    /// Le mint fait autorité sur les identifiants : un 401 du mint conclut
    /// l'impasse même quand le resync est ignoré (throttle de 30 s). Un 401
    /// d'appel applicatif, lui, ne conclut que sur un resync tenté et en
    /// échec — cf. [`M2M::call_hub_endpoint`].
    ///
    /// Parité `get_m2m_token`.
    pub async fn get_token(&self) -> Result<String> {
        self.get_token_attempt(0).await
    }

    async fn get_token_attempt(&self, retry_count: u32) -> Result<String> {
        // App non enregistrée → tentative d'enregistrement (une seule fois,
        // sans incrément de retry — parité).
        if self.registry.credentials().is_none() {
            warn!("⚠️ Application non enregistrée, tentative d'enregistrement…");
            self.registry.register().await.map_err(|err| {
                error!("❌ Impossible d'enregistrer l'application ({err})");
                M2mError::NotRegistered(err.to_string())
            })?;
        }

        // Cooldown M2M (403 SA désactivé ou impasse 401) : aucun appel réseau
        // tant qu'il est actif — l'app réessaiera au prochain cycle
        // applicatif. Levé au premier mint 200. La relecture locale du
        // fichier partagé, elle, n'est jamais throttlée : une réparation
        // poussée par le Hub est adoptée même en plein cooldown.
        let now = self.clock.now_utc();
        // Copie de l'échéance : le garde du mutex est libéré avant tout `await`.
        let cooldown_until = *self.lock_cooldown();
        if let Some(until) = cooldown_until {
            if now < until && !self.adopt_shared_credentials_if_changed().await {
                debug!("⏸️ Cooldown M2M actif jusqu'à {until} — pas de tentative");
                return Err(M2mError::CooldownUntil { until });
            }
        }

        // Token en cache encore valide (marge 2 min) → réutiliser.
        if let Some(token) = self.cached_valid_token() {
            debug!("✅ Token M2M en cache valide");
            return Ok(token);
        }

        debug!("🔄 Obtention d'un nouveau token M2M…");
        let stored = self
            .registry
            .credentials()
            .ok_or_else(|| M2mError::NotRegistered("aucune credentials".to_string()))?;

        let url = format!("{}/api/auth/token", self.config.hub_api_internal_url());
        let response = self
            .http
            .post(&url)
            .form(&[
                ("grant_type", "client_credentials"),
                ("client_id", stored.client_id.as_str()),
                ("client_secret", stored.client_secret.as_str()),
            ])
            .send()
            .await
            .map_err(|err| {
                error!(
                    "❌ Erreur obtention token M2M via {}: {err}",
                    self.config.hub_api_internal_url()
                );
                M2mError::HubUnreachable(err.to_string())
            })?;
        let status = response.status().as_u16();

        if status == 200 {
            let data: Value = response
                .json()
                .await
                .map_err(|err| M2mError::InvalidResponse(format!("token: {err}")))?;
            let access_token = data
                .get("access_token")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    M2mError::InvalidResponse("réponse token sans access_token".to_string())
                })?
                .to_string();
            let expires_at = parse_expires_at(&data, now);
            *self.lock_token() = Some(TokenState {
                access_token: access_token.clone(),
                expires_at,
            });
            // Mint réussi → rétablissement : cooldown, strikes (401 et 403),
            // drapeau de journal d'impasse et flag « canal M2M indisponible »
            // remis à zéro.
            *self.lock_cooldown() = None;
            self.m2m_403_strikes.store(0, Ordering::SeqCst);
            self.m2m_401_strikes.store(0, Ordering::SeqCst);
            self.dead_end_logged.store(false, Ordering::SeqCst);
            self.m2m_unavailable.store(false, Ordering::Relaxed);
            info!("✅ Token M2M obtenu (expire: {expires_at})");
            return Ok(access_token);
        }

        if status == 401 {
            // Secret invalide → resync automatique + retry backoff 2^n.
            // Secret en mémoire capturé avant le resync (garde de course).
            let secret_before = Some(stored.client_secret.as_str());
            if retry_count < MAX_RESYNC_ATTEMPTS {
                warn!(
                    "⚠️ Erreur 401 - Secret invalide (tentative {}/{}); ",
                    retry_count + 1,
                    MAX_RESYNC_ATTEMPTS
                );
                let outcome = self.auto_resync_attempt().await;
                if outcome == ResyncOutcome::Recovered {
                    self.invalidate_token_cache();
                    let backoff = 1u64 << retry_count; // 1 s, 2 s, 4 s
                    info!("🔄 Retry après resync (backoff {backoff}s)…");
                    self.clock.sleep(Duration::from_secs(backoff)).await;
                    return Box::pin(self.get_token_attempt(retry_count + 1)).await;
                }
                // Coupe-circuit de l'impasse : identifiants en mémoire mais
                // refusées → cooldown espacé 15 s → 1 800 s au lieu d'un cycle
                // réseau à chaque appel, un seul ERROR informatif par épisode.
                let cause = resync_cause(outcome);
                return Err(to_resync_error(
                    self.conclude_dead_end(&cause, secret_before),
                ));
            }
            // Trois récupérations réussies, jeton toujours refusé : plus de
            // resync à tenter — le coupe-circuit conclut l'impasse.
            let cause = format!("max tentatives de resync atteint ({MAX_RESYNC_ATTEMPTS})");
            return Err(to_resync_error(
                self.conclude_dead_end(&cause, secret_before),
            ));
        }

        if status == 403 {
            // Service account désactivé (app « pending » sur Hub strict, ou SA
            // suspendu) : le secret est VALIDE et le Hub ne le fait pas tourner
            // à l'approbation → credentials CONSERVÉES, AUCUNE réinscription
            // (sur Hub strict elle serait refusée en 401 « Token M2M requis
            // pour réinscrire » → perte définitive, deadlock post-approbation).
            // Cooldown LONG entre cycles applicatifs (60·2^(n-1) plafonné
            // 300 s), posé dès le premier refus — levé au premier mint 200.
            let strikes = self.m2m_403_strikes.fetch_add(1, Ordering::SeqCst) + 1;
            let cooldown_s = cooldown_seconds(strikes);
            let until = self.clock.now_utc() + chrono::Duration::seconds(cooldown_s as i64);
            *self.lock_cooldown() = Some(until);
            self.m2m_unavailable.store(true, Ordering::Relaxed);
            warn!(
                "⏸️ Mint M2M refusé : 403 SA désactivé (strike #{strikes}) — app en \
                 attente d'approbation ou SA suspendu côté Hub ; credentials \
                 conservées, nouvelle tentative dans {cooldown_s}s"
            );
            return Err(M2mError::CooldownUntil { until });
        }

        let body = response.text().await.unwrap_or_default();
        error!(
            "❌ Échec obtention token M2M: {status} - {}",
            truncate(&body, 200)
        );
        Err(M2mError::TokenRejected { status })
    }

    // -- re-sonde (parité hub_reconnection_loop) -----------------------------

    /// Boucle de re-sonde M2M — parité `hub_reconnection_loop` (app.py) :
    /// retente [`M2M::get_token`] jusqu'au premier mint 200 (app `pending`
    /// approuvée sur Hub strict, SA suspendu réactivé, Hub revenu…), à cadence
    /// constante [`M2M_REPROBE_INTERVAL_S`] — parité de `attempt = 0 if
    /// hub_client.is_registered` : pour une app enregistrée, la boucle Python
    /// re-sonde au palier minimal (15 s), sans montée en palier. Les cooldowns
    /// (403 : 60·2^(n-1) ; resync : 30 s ; impasse 401 :
    /// [`M2M_401_BACKOFF_STEPS_S`]) restent gérés par `get_token`
    /// lui-même, qui ne fait aucun appel réseau tant qu'ils sont actifs.
    /// Vivant dans la tâche de register du lifespan (aucune `JoinHandle`
    /// supplémentaire).
    ///
    /// Tick local : à chaque tour, le fichier partagé est relu
    /// ([`M2M::adopt_shared_credentials_if_changed`]) AVANT toute décision
    /// d'appel réseau — une réparation poussée par le Hub est adoptée en un
    /// tick (15 s), quel que soit le palier du coupe-circuit.
    ///
    /// Retourne `(token, recovered)` : `recovered` est vrai dès qu'au moins un
    /// mint refusé a précédé le 200 — parité `sync_declared_state()` à la
    /// transition refus → succès. Au register, l'état déclaré (deps +
    /// is_shared) est poussé juste après, donc sans token quand le mint est
    /// refusé (app `pending`) : l'appelant le rejoue alors, une fois. Faux
    /// quand le premier mint réussit d'emblée : rien à rejouer.
    ///
    /// Arrêt immédiat sur shutdown (`Err(Shutdown)`) : le mint en cours est
    /// abandonné comme l'attente — un SIGTERM ne doit pas attendre le timeout
    /// HTTP (10 s = grace period Docker).
    pub async fn wait_until_ready(
        &self,
        mut shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> Result<(String, bool)> {
        // Posé à la première tentative refusée. Les `Err` de `get_token` ne
        // sont jamais `Shutdown` : celui-ci sort du `select!` et retourne.
        let mut recovered = false;
        loop {
            // Tick local, jamais throtulé (parité de l'appel à
            // `adopt_shared_credentials_if_changed` après chaque `sleep` de
            // `hub_reconnection_loop`) : le fichier partagé est relu AVANT de
            // décider d'un appel réseau — une réparation poussée par le Hub
            // est adoptée en un tick (15 s), quel que soit le palier du
            // coupe-circuit.
            self.adopt_shared_credentials_if_changed().await;
            // Mint sous `select!` : l'arrêt est observé même pendant une
            // requête HTTP en cours.
            let minted = tokio::select! {
                result = self.get_token() => Some(result),
                changed = shutdown.changed() => {
                    // Sender droppé ou flag posé → arrêt immédiat.
                    if changed.is_err() || *shutdown.borrow_and_update() {
                        return Err(M2mError::Shutdown);
                    }
                    None
                }
            };
            match minted {
                Some(Ok(token)) => return Ok((token, recovered)),
                Some(Err(err)) => {
                    recovered = true;
                    debug!(
                        "⏳ Canal M2M indisponible ({err}) — re-sonde dans {M2M_REPROBE_INTERVAL_S}s"
                    );
                }
                None => {}
            }
            tokio::select! {
                () = self.clock.sleep(Duration::from_secs(M2M_REPROBE_INTERVAL_S)) => {}
                changed = shutdown.changed() => {
                    // Sender droppé ou flag posé → arrêt immédiat.
                    if changed.is_err() || *shutdown.borrow_and_update() {
                        return Err(M2mError::Shutdown);
                    }
                }
            }
        }
    }

    // -- veille locale du fichier partagé -----------------------------------

    /// Veille locale du fichier partagé — parité du tick de
    /// `hub_reconnection_loop` une fois le canal M2M établi : toutes les
    /// [`M2M_REPROBE_INTERVAL_S`], le fichier est relu
    /// ([`M2M::adopt_shared_credentials_if_changed`]) ; une réparation poussée
    /// par le Hub est adoptée en 15 s, quel que soit le palier du coupe-circuit.
    /// Canal refusé ([`M2M::is_m2m_unavailable`]), la veille retente en plus
    /// le mint ([`M2M::get_token`]) : sans aucun réseau pendant le cooldown,
    /// donc à l'échéance de chaque palier du coupe-circuit — jamais plus
    /// vite. Le mint 200 qui suit une adoption signale le rétablissement au
    /// Hub (`last_used_at`). Lancée par le lifespan (`app::register_task`) au
    /// premier jeton 200 ; rend la main sur shutdown (même `select!` que
    /// [`M2M::wait_until_ready`]).
    ///
    /// La veille n'attend que l'horloge injectée : une horloge de test doit
    /// suspendre réellement ses `sleep` — sinon la veille tourne à vide (en
    /// rendant quand même la main au runtime à chaque tour).
    pub async fn watch_shared_credentials(&self, mut shutdown: tokio::sync::watch::Receiver<bool>) {
        // Arrêt déjà demandé : rien à veiller.
        if *shutdown.borrow_and_update() {
            return;
        }
        loop {
            // Rend la main au runtime à chaque tour : la veille n'a aucun
            // appel réseau pour la suspendre, et une horloge de test au sleep
            // instantané monopoliserait sinon son thread (runtime mono-thread
            // gelé, shutdown compris).
            tokio::task::yield_now().await;
            self.adopt_shared_credentials_if_changed().await;
            // Canal M2M refusé (401/403) : retenter le mint, comme la boucle
            // Python relancée. `get_token` ne fait AUCUN réseau pendant le
            // cooldown (`CooldownUntil`) : le rappel tombe à l'échéance de
            // chaque palier du coupe-circuit, jamais plus vite. Un mint 200
            // met à jour `last_used_at` côté Hub — c'est le critère de
            // réussite de la réparation.
            if self.is_m2m_unavailable() {
                tokio::select! {
                    result = self.get_token() => {
                        let _ = result;
                    }
                    changed = shutdown.changed() => {
                        // Sender droppé ou flag posé → arrêt immédiat.
                        if changed.is_err() || *shutdown.borrow_and_update() {
                            return;
                        }
                    }
                }
            }
            tokio::select! {
                () = self.clock.sleep(Duration::from_secs(M2M_REPROBE_INTERVAL_S)) => {}
                changed = shutdown.changed() => {
                    // Sender droppé ou flag posé → arrêt immédiat.
                    if changed.is_err() || *shutdown.borrow_and_update() {
                        return;
                    }
                }
            }
            if *shutdown.borrow_and_update() {
                return;
            }
        }
    }

    // -- call_hub_endpoint ---------------------------------------------------

    /// Appelle directement un endpoint de l'API Hub avec authentification.
    /// Ordre d'auth : `auth_token` explicite > `user_token_context`
    /// (piggyback utilisateur) > M2M. Retour `None` si erreur bloquante ;
    /// dictionnaire `{"error", "status_code"}` sur statut HTTP ≠ 200 (parité).
    /// 401 → resync gardé par le coupe-circuit + 1 retry. Un 401 d'appel ne
    /// prouve rien sur les identifiants M2M (jeton utilisateur en piggyback,
    /// jeton refusé par un pair) : seul un resync TENTÉ et en échec conclut
    /// l'épisode d'impasse, comme pour un jeton refusé (coupe-circuit armé,
    /// un seul `ERROR` informatif) ; un resync ignoré (throttle de 30 s,
    /// cooldown déjà armé) ne conclut rien. Dans les deux cas l'appel est
    /// abandonné — `None`, en `DEBUG`.
    /// 5xx/erreur réseau → outbox (si sink branché) pour les écritures
    /// uniquement — les GET ne partent JAMAIS en outbox (replay incomplet :
    /// query params non transportés, incident 09/11/2026).
    pub async fn call_hub_endpoint(
        &self,
        endpoint: &str,
        method: &str,
        timeout: Duration,
        auth_token: Option<&str>,
        body: Option<Value>,
    ) -> Option<Value> {
        self.call_hub_endpoint_inner(endpoint, method, timeout, auth_token, body, true)
            .await
    }

    /// Requête multipart sortante (backup sync-to-hub : fichier ZIP + champs
    /// de métadonnées vers `POST /api/apps/{slug}/backup`) — même résolution
    /// d'authentification et 401-resync que [`M2M::call_hub_endpoint`].
    /// NB : pas de garantie outbox ici — le payload multipart n'est pas
    /// rejouable en JSON (garantie JSON-only de l'outbox, convention m2m) ;
    /// les erreurs réseau/5xx sont journalisées et remontées à l'appelant.
    pub async fn call_hub_endpoint_multipart(
        &self,
        endpoint: &str,
        method: &str,
        timeout: Duration,
        auth_token: Option<&str>,
        upload: &MultipartUpload,
    ) -> Option<Value> {
        self.call_hub_endpoint_multipart_inner(endpoint, method, timeout, auth_token, upload, true)
            .await
    }

    async fn call_hub_endpoint_multipart_inner(
        &self,
        endpoint: &str,
        method: &str,
        timeout: Duration,
        auth_token: Option<&str>,
        upload: &MultipartUpload,
        allow_401_retry: bool,
    ) -> Option<Value> {
        let token = self.resolve_call_token(auth_token).await?;
        let url = format!(
            "{}{}",
            self.config.hub_api_internal_url().trim_end_matches('/'),
            endpoint
        );
        let Ok(verb) = reqwest::Method::from_bytes(method.as_bytes()) else {
            error!("❌ Méthode HTTP invalide : {method}");
            return None;
        };
        debug!("📡 Appel Hub (multipart): {method} {url}");

        let mut form = reqwest::multipart::Form::new();
        for (name, value) in &upload.fields {
            form = form.text(name.clone(), value.clone());
        }
        form = form.part(
            upload.file_field.clone(),
            reqwest::multipart::Part::bytes(upload.file_bytes.clone())
                .file_name(upload.file_name.clone())
                .mime_str(&upload.file_content_type)
                .ok()?,
        );

        let response = match self
            .http
            .request(verb, &url)
            .header("Authorization", format!("Bearer {token}"))
            .header("X-Slug", self.config.app_slug.clone())
            .timeout(timeout)
            .multipart(form)
            .send()
            .await
        {
            Ok(response) => response,
            Err(err) => {
                error!("❌ Erreur réseau appel Hub (multipart): {err}");
                // Pas d'outbox : le ZIP ne passe pas en JSON (JSON-only).
                warn!(
                    "⚠️ Multipart {method} {endpoint} non rejouable en outbox \
                     (JSON-only) — retry applicatif requis"
                );
                return None;
            }
        };
        let status = response.status().as_u16();

        if status == 200 {
            let bytes = match response.bytes().await {
                Ok(bytes) => bytes,
                Err(err) => {
                    warn!("⚠️ Corps de réponse illisible : {err}");
                    return Some(json!({"success": true, "content": ""}));
                }
            };
            return match serde_json::from_slice::<Value>(&bytes) {
                Ok(value) => Some(value),
                Err(_) => {
                    let text = String::from_utf8_lossy(&bytes);
                    Some(json!({"success": true, "content": truncate(&text, 500)}))
                }
            };
        }

        if status == 401 && allow_401_retry {
            warn!("⚠️ 401 sur {method} {url} (multipart), tentative de resync…");
            // Resync sans récupération : l'appel est abandonné — trace DEBUG.
            // L'épisode n'est conclu que par un resync tenté et en échec.
            if let Err(_abandon) = self.resync_for_call().await {
                debug!("❌ Resync échoué, abandon de l'appel Hub (multipart)");
                return None;
            }
            self.invalidate_token_cache();
            return Box::pin(self.call_hub_endpoint_multipart_inner(
                endpoint, method, timeout, None, upload, false,
            ))
            .await;
        }

        let text = response.text().await.unwrap_or_default();
        let error_text = truncate(&text, 200);
        error!("❌ Erreur appel Hub (multipart): {status} - {error_text}");
        Some(json!({"error": error_text, "status_code": status}))
    }

    /// Résolution du token d'appel : explicite > ContextVar (piggyback) >
    /// M2M. Factorisation des deux variants d'appel (JSON et multipart) —
    /// comportement et logs identiques à l'extraction inline d'origine.
    async fn resolve_call_token(&self, auth_token: Option<&str>) -> Option<String> {
        match auth_token.filter(|t| !t.is_empty()) {
            Some(token) => Some(token.to_string()),
            None => match current_user_token().filter(|t| !t.is_empty()) {
                Some(piggyback) => Some(piggyback),
                None => match self.get_token().await {
                    Ok(token) => Some(token),
                    Err(err) => {
                        error!("❌ Impossible d'obtenir un token M2M pour appeler le Hub ({err})");
                        None
                    }
                },
            },
        }
    }

    async fn call_hub_endpoint_inner(
        &self,
        endpoint: &str,
        method: &str,
        timeout: Duration,
        auth_token: Option<&str>,
        body: Option<Value>,
        allow_401_retry: bool,
    ) -> Option<Value> {
        // Résolution du token : explicite > ContextVar (piggyback) > M2M.
        let token = self.resolve_call_token(auth_token).await?;

        let url = format!(
            "{}{}",
            self.config.hub_api_internal_url().trim_end_matches('/'),
            endpoint
        );
        let Ok(verb) = reqwest::Method::from_bytes(method.as_bytes()) else {
            error!("❌ Méthode HTTP invalide : {method}");
            return None;
        };
        debug!("📡 Appel Hub: {method} {url}");

        let mut request = self
            .http
            .request(verb, &url)
            .header("Authorization", format!("Bearer {token}"))
            .header("X-Slug", self.config.app_slug.clone())
            .timeout(timeout);
        if let Some(payload) = &body {
            request = request.json(payload);
        }
        let response = match request.send().await {
            Ok(response) => response,
            Err(err) => {
                error!("❌ Erreur réseau appel Hub: {err}");
                if method.eq_ignore_ascii_case("GET") {
                    warn!(
                        "⚠️ GET {endpoint} sur le Hub en erreur réseau — pas d'outbox \
                         (lecture : l'appelant refetchera)"
                    );
                    return None;
                }
                self.enqueue_guarantee(
                    url.clone(),
                    method.to_string(),
                    None,
                    body.clone(),
                    Some("hub".to_string()),
                    json!({"type": "m2m", "slug": "hub"}),
                )
                .await;
                return None;
            }
        };
        let status = response.status().as_u16();

        if status == 200 {
            // JSON si possible, sinon contenu brut tronqué (parité).
            let bytes = match response.bytes().await {
                Ok(bytes) => bytes,
                Err(err) => {
                    warn!("⚠️ Corps de réponse illisible : {err}");
                    return Some(json!({"success": true, "content": ""}));
                }
            };
            return match serde_json::from_slice::<Value>(&bytes) {
                Ok(value) => Some(value),
                Err(_) => {
                    let text = String::from_utf8_lossy(&bytes);
                    Some(json!({"success": true, "content": truncate(&text, 500)}))
                }
            };
        }

        if status == 401 && allow_401_retry {
            warn!("⚠️ 401 sur {method} {url}, tentative de resync…");
            // Resync sans récupération : l'appel est abandonné — trace DEBUG.
            // L'épisode n'est conclu que par un resync tenté et en échec.
            if let Err(_abandon) = self.resync_for_call().await {
                debug!("❌ Resync échoué, abandon de l'appel Hub");
                return None;
            }
            self.invalidate_token_cache();
            // Parité : le retry ne repasse PAS le token explicite — la
            // résolution repart de zéro (ContextVar puis M2M).
            return Box::pin(
                self.call_hub_endpoint_inner(endpoint, method, timeout, None, body, false),
            )
            .await;
        }

        let text = response.text().await.unwrap_or_default();
        let error_text = truncate(&text, 200);
        error!("❌ Erreur appel Hub: {status} - {error_text}");
        let error_value = json!({"error": error_text, "status_code": status});
        if status >= 500 {
            if method.eq_ignore_ascii_case("GET") {
                warn!(
                    "⚠️ GET {endpoint} en échec {status} sur le Hub — pas d'outbox \
                     (lecture : l'appelant refetchera)"
                );
                return Some(error_value);
            }
            self.enqueue_guarantee(
                url.clone(),
                method.to_string(),
                None,
                body.clone(),
                Some("hub".to_string()),
                json!({"type": "m2m", "slug": "hub"}),
            )
            .await;
        }
        Some(error_value)
    }

    // -- discovery -----------------------------------------------------------

    /// Découvre les services partagés (`GET /api/apps/discover`, headers
    /// `Authorization` + `X-Slug`). Cache TTL 60 s ; en cas d'échec, le
    /// dernier cache est conservé (parité `discover_services`).
    pub async fn discover(&self) -> Vec<Service> {
        self.discover_inner(false).await
    }

    /// Découverte en ignorant le cache (parité `force_refresh=True` des
    /// routes `/api/apps/discover` et `/api/m2m/discover`).
    pub async fn discover_force(&self) -> Vec<Service> {
        self.discover_inner(true).await
    }

    /// Services du cache courant (sans réseau) — parité
    /// `hub_client._discovered_services` (lecture pure).
    pub fn cached_discovered_services(&self) -> Vec<Service> {
        self.cached_services()
    }

    /// Date du dernier fetch de découverte réussi — parité
    /// `hub_client._discovered_services_fetched_at`.
    pub fn discovered_fetched_at(&self) -> Option<DateTime<Utc>> {
        self.lock_discovered().as_ref().map(|(at, _)| *at)
    }

    async fn discover_inner(&self, force_refresh: bool) -> Vec<Service> {
        if !force_refresh {
            if let Some((fetched_at, services)) = self.lock_discovered().as_ref() {
                let elapsed = (self.clock.now_utc() - *fetched_at).num_seconds();
                if elapsed < DISCOVERED_SERVICES_CACHE_TTL_SECONDS {
                    debug!(
                        "✅ Services découverts en cache ({} services)",
                        services.len()
                    );
                    return services.clone();
                }
            }
        }

        info!("🔍 Découverte des services partagés via le Hub…");
        let token = match self.get_token().await {
            Ok(token) => token,
            Err(err) => {
                error!("❌ Impossible d'obtenir un token M2M pour la découverte ({err})");
                return self.cached_services();
            }
        };

        let url = format!("{}/api/apps/discover", self.config.hub_api_internal_url());
        let response = match self
            .http
            .get(&url)
            .header("Authorization", format!("Bearer {token}"))
            .header("X-Slug", self.config.app_slug.clone())
            // Parité : timeout défaut du client httpx (10 s).
            .timeout(Duration::from_secs(10))
            .send()
            .await
        {
            Ok(response) => response,
            Err(err) => {
                error!("❌ Erreur découverte services: {err}");
                return self.cached_services();
            }
        };
        let status = response.status().as_u16();
        if status != 200 {
            let text = response.text().await.unwrap_or_default();
            error!(
                "❌ Échec découverte services: {status} - {}",
                truncate(&text, 200)
            );
            return self.cached_services();
        }

        let data: Value = match response.json().await {
            Ok(data) => data,
            Err(err) => {
                error!("❌ Découverte : réponse illisible ({err})");
                return self.cached_services();
            }
        };
        // Clés acceptées : shared_services (priorité) | services | apps | liste brute.
        let entries = if let Some(list) = data.as_array() {
            list.clone()
        } else {
            ["shared_services", "services", "apps"]
                .iter()
                .find_map(|key| data.get(*key).and_then(Value::as_array).cloned())
                .unwrap_or_default()
        };
        let services: Vec<Service> = entries
            .iter()
            .filter_map(registry_discovery::service_from_json)
            .collect();

        let count = services.len();
        *self.lock_discovered() = Some((self.clock.now_utc(), services.clone()));
        info!("✅ {count} service(s) partagé(s) découvert(s)");
        services
    }

    fn cached_services(&self) -> Vec<Service> {
        self.lock_discovered()
            .as_ref()
            .map(|(_, services)| services.clone())
            .unwrap_or_default()
    }

    /// Récupère un service découvert par son slug (cache, sans refresh
    /// forcé) — parité `get_service_by_slug(slug, force_refresh=False)`.
    pub async fn get_service_by_slug(&self, slug: &str) -> Option<Service> {
        self.find_service(slug, false).await
    }

    async fn find_service(&self, slug: &str, force_refresh: bool) -> Option<Service> {
        self.discover_inner(force_refresh)
            .await
            .into_iter()
            .find(|service| service.slug == slug)
    }

    // -- call_discovered_service ---------------------------------------------

    /// Appelle un service découvert dynamiquement via M2M. Headers
    /// `Authorization` + `X-Slug: <service_slug>` ; service absent →
    /// re-découverte forcée ; 401 → resync gardé par le coupe-circuit + 1
    /// retry ; 404 → re-découverte + 1 retry ; 5xx/erreur réseau → outbox
    /// (si sink) pour les écritures uniquement, format `Bytes` exclu
    /// (garantie JSON-only).
    ///
    /// Resync TENTÉ et en échec après un 401 : l'épisode d'impasse est
    /// conclu comme pour un jeton refusé (coupe-circuit armé, un seul `ERROR`
    /// informatif), l'appel est abandonné et rend l'échéance armée —
    /// [`M2mError::CooldownUntil`]. [`M2mError::ResyncFailed`] quand aucun
    /// cooldown n'est armé : identifiants remplacés pendant le resync, ou
    /// resync ignoré (throttle de 30 s) — rien à conclure, le prochain mint
    /// décide ; cf. [`M2M::call_hub_endpoint`].
    pub async fn call_discovered_service(
        &self,
        service_slug: &str,
        endpoint: &str,
        method: &str,
        timeout: Duration,
        response_format: ResponseFormat,
        body: Option<Value>,
    ) -> Result<Response> {
        self.call_discovered_inner(
            service_slug,
            endpoint,
            method,
            timeout,
            response_format,
            body,
            true,
            true,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn call_discovered_inner(
        &self,
        service_slug: &str,
        endpoint: &str,
        method: &str,
        timeout: Duration,
        response_format: ResponseFormat,
        body: Option<Value>,
        retry_on_401: bool,
        retry_on_discover: bool,
    ) -> Result<Response> {
        // Service découvert (re-découverte forcée si absent du cache).
        let mut service = self.find_service(service_slug, false).await;
        if service.is_none() && retry_on_discover {
            warn!("⚠️ Service '{service_slug}' non trouvé, rafraîchissement du cache…");
            service = self.find_service(service_slug, true).await;
        }
        let service = match service {
            Some(service) if !service.api_url.is_empty() => service,
            Some(_) => {
                error!("❌ Pas d'api_url pour le service '{service_slug}'");
                return Err(M2mError::ServiceNotFound(service_slug.to_string()));
            }
            None => {
                error!("❌ Service '{service_slug}' non trouvé parmi les services partagés");
                return Err(M2mError::ServiceNotFound(service_slug.to_string()));
            }
        };

        let token = self.get_token().await.map_err(|err| {
            error!("❌ Impossible d'obtenir un token M2M pour appeler {service_slug} ({err})");
            err
        })?;

        let url = format!("{}{}", service.api_url.trim_end_matches('/'), endpoint);
        debug!("📡 Appel service découvert: {method} {url} (X-Slug: {service_slug})");
        let Ok(verb) = reqwest::Method::from_bytes(method.as_bytes()) else {
            error!("❌ Méthode HTTP invalide : {method}");
            return Err(M2mError::InvalidResponse(format!(
                "méthode HTTP invalide : {method}"
            )));
        };
        let mut request = self
            .http
            .request(verb, &url)
            .header("Authorization", format!("Bearer {token}"))
            // Identification du service cible.
            .header("X-Slug", service_slug)
            .timeout(timeout);
        if let Some(payload) = &body {
            request = request.json(payload);
        }

        let response = match request.send().await {
            Ok(response) => response,
            Err(err) => {
                error!("❌ Erreur appel service {service_slug}: {err}");
                return self
                    .service_failure(
                        service_slug,
                        &url,
                        method,
                        endpoint,
                        body,
                        response_format,
                        None, // erreur réseau → outbox si écriture JSON (parité L1313)
                        M2mError::Network(err.to_string()),
                    )
                    .await;
            }
        };
        let status = response.status().as_u16();

        if status == 200 {
            debug!("✅ Réponse OK de {service_slug}");
            let bytes = response
                .bytes()
                .await
                .map_err(|err| M2mError::Network(err.to_string()))?;
            return Ok(match response_format {
                ResponseFormat::Bytes => Response {
                    status,
                    json: None,
                    bytes: Some(bytes.to_vec()),
                },
                ResponseFormat::Json => Response {
                    status,
                    json: serde_json::from_slice(&bytes).ok(),
                    bytes: None,
                },
            });
        }

        if status == 401 && retry_on_401 {
            // Token rejeté → resync et retry (une seule fois). Resync sans
            // récupération : l'appel est abandonné — l'échéance du cooldown
            // armé quand il y en a un, sinon l'erreur d'abandon.
            warn!("⚠️ 401 sur {method} {url}, tentative de resync…");
            if let Err(abandon) = self.resync_for_call().await {
                debug!("❌ Resync échoué, abandon de l'appel");
                return Err(match abandon {
                    CallAbandon::Cooldown(until) => M2mError::CooldownUntil { until },
                    CallAbandon::WithoutCooldown(reason) => {
                        M2mError::ResyncFailed(reason.to_string())
                    }
                });
            }
            self.invalidate_token_cache();
            info!("🔄 Retry après resync…");
            return Box::pin(self.call_discovered_inner(
                service_slug,
                endpoint,
                method,
                timeout,
                response_format,
                body,
                false,
                false,
            ))
            .await;
        }

        if status == 404 && retry_on_discover {
            // Service peut avoir changé d'URL → re-découvrir (une seule fois).
            warn!("⚠️ 404 sur {url}, le service a peut-être changé d'URL…");
            return Box::pin(self.call_discovered_inner(
                service_slug,
                endpoint,
                method,
                timeout,
                response_format,
                body,
                retry_on_401,
                false,
            ))
            .await;
        }

        let text = response.text().await.unwrap_or_default();
        error!(
            "❌ Erreur appel service {service_slug}: {status} - {}",
            truncate(&text, 200)
        );
        self.service_failure(
            service_slug,
            &url,
            method,
            endpoint,
            body,
            response_format,
            Some(status),
            M2mError::ServiceError {
                slug: service_slug.to_string(),
                status,
            },
        )
        .await
    }

    /// Chemin d'erreur commun : outbox uniquement pour les écritures non-GET
    /// en JSON (incidents 09/11 : GET exclus — replay sans query params ;
    /// bytes/stream exclus — garantie JSON-only) ET uniquement sur **5xx ou
    /// erreur réseau** (`http_status = None`) — un 4xx métier (400/409/422)
    /// n'est JAMAIS rejoué (gate parité hub_client.py L1285). Retourne
    /// toujours une erreur enrichie.
    #[allow(clippy::too_many_arguments)]
    async fn service_failure(
        &self,
        service_slug: &str,
        url: &str,
        method: &str,
        endpoint: &str,
        body: Option<Value>,
        response_format: ResponseFormat,
        http_status: Option<u16>,
        error: M2mError,
    ) -> Result<Response> {
        if response_format != ResponseFormat::Json {
            error!("❌ Erreur binaire service {service_slug} — pas d'outbox (JSON-only)");
            return Err(error);
        }
        if method.eq_ignore_ascii_case("GET") {
            warn!(
                "⚠️ GET {endpoint} en échec sur {service_slug} — pas d'outbox \
                 (lecture : l'appelant refetchera)"
            );
            return Err(error);
        }
        if let Some(status) = http_status {
            if status < 500 {
                warn!(
                    "⚠️ HTTP {status} métier sur {service_slug}{endpoint} — pas \
                     d'outbox (erreur client : le replay échouerait pareil)"
                );
                return Err(error);
            }
        }
        self.enqueue_guarantee(
            url.to_string(),
            method.to_string(),
            None,
            body,
            Some(service_slug.to_string()),
            json!({"type": "m2m", "slug": service_slug}),
        )
        .await;
        Err(error)
    }

    // -- garantie outbox -----------------------------------------------------

    /// Enqueue best-effort via le sink branché (`None` → message perdu,
    /// journalisé — l'outbox Task 7 branchera le sink réel).
    async fn enqueue_guarantee(
        &self,
        target_url: String,
        method: String,
        headers: Option<Value>,
        payload: Option<Value>,
        target_slug: Option<String>,
        auth_context: Value,
    ) -> Option<i64> {
        let Some(sink) = self.sink_upgraded() else {
            warn!(
                "⚠️ Pas de sink de garantie branché — message non rejouable \
                 ({method} {target_url})"
            );
            return None;
        };
        let id = sink
            .enqueue(
                target_url,
                method,
                headers,
                payload,
                target_slug,
                Some(auth_context),
                OUTBOX_DEFAULT_MAX_RETRIES,
            )
            .await;
        Some(id)
    }
}

// ---------------------------------------------------------------------------
// AuthProvider — implémentation M2M (callback de livraison outbox)
// ---------------------------------------------------------------------------

#[async_trait]
impl AuthProvider for M2M {
    /// Régénère un token M2M frais (cache marge 2 min inclus) — parité du
    /// callback `_outbox_auth_provider` : `{"Authorization": "Bearer …",
    /// "X-Slug": slug}` ou `None` si le mint échoue (dict vide Python).
    /// Le token n'est jamais loggé.
    async fn headers(&self, target_slug: Option<&str>) -> Option<Value> {
        let token = self.get_token().await.ok()?;
        let slug = target_slug.unwrap_or("unknown");
        Some(json!({
            "Authorization": format!("Bearer {token}"),
            "X-Slug": slug,
        }))
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Client HTTP partagé : TLS rustls, gzip, timeout défaut 10 s (parité httpx).
fn build_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .use_rustls_tls()
        .gzip(true)
        .timeout(Duration::from_secs(10))
        .build()
        .expect("client reqwest (rustls) — configuration statique valide")
}

/// Troncature par caractères (parité `text[:200]` / `[:500]` Python).
pub(crate) fn truncate(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cooldown_seconds_growth_and_cap() {
        // 60·2^(n-1) plafonné 300 s : 60, 120, 240, puis cap dès le strike 4.
        let growth: Vec<u64> = (1..=6).map(cooldown_seconds).collect();
        assert_eq!(growth, vec![60, 120, 240, 300, 300, 300]);
        assert_eq!(cooldown_seconds(7), M2M_403_COOLDOWN_MAX_S);
        assert_eq!(
            cooldown_seconds(50),
            M2M_403_COOLDOWN_MAX_S,
            "pas d'overflow"
        );
    }

    #[test]
    fn test_dead_end_cooldown_seconds_growth_and_cap() {
        // Paliers du coupe-circuit 401 (parité _M2M_401_BACKOFF_STEPS_S) :
        // 15, 30, 60, 120, 300, 600, 1 200 s, puis 1 800 s en plafond.
        assert_eq!(
            M2M_401_BACKOFF_STEPS_S,
            [15, 30, 60, 120, 300, 600, 1200, 1800]
        );
        let growth: Vec<u64> = (1..=10).map(dead_end_cooldown_seconds).collect();
        assert_eq!(
            growth,
            vec![15, 30, 60, 120, 300, 600, 1200, 1800, 1800, 1800]
        );
        assert_eq!(dead_end_cooldown_seconds(0), 15, "strikes 0 → palier 1");
        assert_eq!(dead_end_cooldown_seconds(u32::MAX), 1800, "pas d'overflow");
    }

    #[test]
    fn test_user_token_guard_thread_scope_reset() {
        // Hors runtime tokio : fallback thread-local (set → reset).
        assert_eq!(current_user_token(), None);
        {
            let _guard = user_token_context(Some("tok-ctx".to_string()));
            assert_eq!(current_user_token().as_deref(), Some("tok-ctx"));
            {
                let _inner = user_token_context(Some("tok-inner".to_string()));
                assert_eq!(current_user_token().as_deref(), Some("tok-inner"));
            }
            // Restauration de la valeur précédente (set → reset → set initial).
            assert_eq!(current_user_token().as_deref(), Some("tok-ctx"));
        }
        assert_eq!(current_user_token(), None);
        // Variant None : pose « pas de token » (écrase un éventuel M2M ? non —
        // le None ne masque pas le M2M, il est simplement ignoré).
        let _guard = user_token_context(None);
        assert_eq!(current_user_token(), None);
    }

    #[tokio::test]
    async fn test_user_token_guard_nesting_same_task() {
        // Chemin TASK (map par tokio::task::Id) — review I3 : le drop doit
        // restaurer `previous` (équivalent ContextVar.reset), pas supprimer
        // l'entrée (sinon le nesting perd le token externe). Tout le scénario
        // vit dans tokio::spawn pour garantir un contexte de tâche.
        tokio::spawn(async {
            assert_eq!(current_user_token(), None, "aucun token avant le guard");

            let outer = user_token_context(Some("tok-outer".to_string()));
            assert_eq!(current_user_token().as_deref(), Some("tok-outer"));

            let inner = user_token_context(Some("tok-inner".to_string()));
            assert_eq!(current_user_token().as_deref(), Some("tok-inner"));

            drop(inner);
            assert_eq!(
                current_user_token().as_deref(),
                Some("tok-outer"),
                "nesting même tâche : le drop interne restaure le token externe"
            );

            drop(outer);
            assert_eq!(
                current_user_token(),
                None,
                "drop externe : plus aucun token"
            );
        })
        .await
        .expect("tâche de nesting sans panic");
    }

    #[test]
    fn test_service_from_json_defaults_and_skips_slugless() {
        let svc = registry_discovery::service_from_json(&json!({
            "slug": "svc",
            "is_healthy": false,
        }))
        .expect("service minimal");
        assert_eq!(svc.name, "svc");
        assert_eq!(svc.api_url, "");
        assert!(!svc.is_healthy);
        assert!(svc.is_shared);
        assert_eq!(svc.status.as_deref(), Some("offline"));
        assert!(registry_discovery::service_from_json(&json!({"api_url": "x"})).is_none());
    }
}
