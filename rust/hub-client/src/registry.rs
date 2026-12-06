// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

//! Registry — auto-enregistrement au Hub, credentials partagées, self-heal.
//!
//! Parité stricte avec `hub_socle/hub_client.py` (partie register) :
//! - lock fichier `storage/.hub_register.lock` (flock, multi-workers) ;
//! - credentials `storage/.hub_credentials` 3 lignes
//!   `client_id\nclient_secret\nversion`, mode `0600` ;
//! - re-register complet si la version de l'app a changé (rotation M2M) ;
//! - override env `M2M_CLIENT_ID`/`M2M_CLIENT_SECRET` (déploiements pilotés) ;
//! - self-heal (chaîne Python complète, parité `_do_register` + `_recover_credentials`)
//!   : 409 / 200-sans-secret → re-register TRUSTED (même payload, mint SA) ;
//!   trusted 200-sans-secret → fallback legacy `POST /api/apps/me/regenerate-secret`
//!   (headers `X-Slug` + `X-Client-ID`) ; trusted 404 → purge + register frais ;
//!   resync 401 → même chaîne avec cooldown 30 s (`Registry::auto_resync_detailed`,
//!   réservée à la caisse et consommée par `m2m`, seul appelant : la garde du
//!   coupe-circuit de l'impasse 401 vit en amont, côté `m2m` ; l'horodatage
//!   de tentative est posé aussi sur un échec, et l'issue détaillée
//!   (`ResyncOutcome`) alimente le journal d'impasse côté `m2m`) ; aucune
//!   voie de resync du registry n'est publique ;
//! - relecture locale du fichier partagé : adoption sans appel réseau quand
//!   la mémoire est vide ou que le secret du fichier diffère — jamais
//!   throttlée, consommée par `m2m` à chaque tick de re-sonde ;
//! - mint d'un token SA avant le register quand des credentials locales
//!   existent (mode enforced du Hub, parité `_mint_access_token`) ;
//! - `push_depends` : depends.yaml → `POST /api/apps/dependencies` ;
//! - boucle de fond [`Registry::run_register_loop`] : backoff 1/2/4… s cap 60 s,
//!   ne panic jamais, arrêt propre via `watch`.
//!
//! Divergence assumée vs socle Python : sur un cache-hit de credentials
//! (version inchangée), le socle pousse immédiatement depends.yaml + is_shared
//! (`_sync_state_to_hub`). En Rust ces poussées sont des méthodes explicites
//! (`push_depends`, …) invoquées par l'app après `register()` — le registry
//! reste sans dépendance vers la couche M2M (c'est M2M qui consomme Registry).

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use chrono::{DateTime, Utc};
use fs2::FileExt;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use crate::config::Config;

// ---------------------------------------------------------------------------
// Constantes de parité (copiées du socle, verbatim)
// ---------------------------------------------------------------------------

/// Dossier storage primaire (conteneur). Fallback `/tmp` si non accessible en
/// écriture — parité `_select_storage_dir` (probe d'écriture réel).
pub const DEFAULT_STORAGE_DIR: &str = "/app/storage";
pub const CREDENTIALS_FILE_NAME: &str = ".hub_credentials";
pub const REGISTER_LOCK_FILE_NAME: &str = ".hub_register.lock";

/// Cooldown entre resyncs automatiques (401) — parité `_auto_resync`.
pub const RESYNC_COOLDOWN_SECONDS: i64 = 30;

/// Issue d'un resync automatique ([`Registry::auto_resync_detailed`]) —
/// parité `_ResyncOutcome` du socle Python. Le journal d'impasse de `m2m` en
/// tire la cause de l'échec — resync *ignoré* (aucun appel réseau), *refusé*
/// par le Hub, *impossible* (Hub injoignable) ou *en échec* (autre statut) —
/// jamais un « rattrapage-tout » : la cause annoncée est celle de l'échec
/// réel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResyncOutcome {
    /// Credentials récupérées (rotation côté Hub, adoption du fichier
    /// partagé, fallback legacy).
    Recovered,
    /// Resync ignoré, sans appel réseau : cooldown M2M actif (garde de
    /// `m2m`) ou moins de 30 s depuis la dernière tentative.
    Throttled,
    /// Ré-inscription tentée et refusée par le Hub (401 « Token M2M requis
    /// pour réinscrire cette application ») : signature de l'impasse — jeton
    /// 401, puis ré-inscription 401.
    Refused,
    /// Ré-inscription tentée, Hub injoignable (erreur réseau).
    Unreachable,
    /// Ré-inscription tentée, autre statut — ou réponse incohérente.
    Failed,
}

/// Marqueur idempotent envoyé sur CHAQUE POST register (valeur `"1"`) : un Hub
/// récent répond alors `secret_rotated:false` sans ré-émettre le secret quand
/// la preuve M2M du token SA est valide (anti-course multi-instances). Un Hub
/// legacy ignore ce header et tourne le secret comme aujourd'hui (compat
/// ascendante bidirectionnelle).
pub const REGISTER_IDEMPOTENT_HEADER: &str = "X-Hub-Register-Idempotent";

/// Fallback d'expiration d'un token sans `expires_at` — parité 28 min.
pub const TOKEN_EXPIRY_FALLBACK_MINUTES: i64 = 28;
/// Marge de renouvellement du token en cache — parité 2 min.
pub const TOKEN_CACHE_MARGIN_MINUTES: i64 = 2;

/// Gigue des paliers du coupe-circuit 401 : ± 20 % — parité
/// `_M2M_JITTER_RATIO`. Appliquée via [`Clock::jitter_factor`] : réelle sur
/// [`SystemClock`], neutre (1,0) sur [`MockClock`] pour des tests exacts.
pub const M2M_JITTER_RATIO: f64 = 0.2;

// ---------------------------------------------------------------------------
// Horloge injectable (deadlines cooldown/cache testables sans sleep réel)
// ---------------------------------------------------------------------------

/// Horloge de référence pour les deadlines (cooldowns, caches, backoffs).
/// Distinguer de [`crate::clock::HubClock`] (autorité temps de *logging*, non
/// injectable) : [`Clock`] pilote la logique de résilience et s'injecte via
/// `with_clock` — les tests avancent une horloge virtuelle au lieu de dormir.
pub trait Clock: Send + Sync + 'static {
    fn now_utc(&self) -> DateTime<Utc>;
    /// Attend `duration`. Les horloges de test avancent virtuellement et
    /// retournent immédiatement (aucun sleep réel dans les tests).
    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>>;
    /// Facteur de gigue des paliers du coupe-circuit 401 (parité
    /// `_apply_jitter`, ± [`M2M_JITTER_RATIO`]). Défaut neutre : les horloges
    /// de test gardent des durées exactes ; [`SystemClock`] porte la gigue
    /// réelle.
    fn jitter_factor(&self) -> f64 {
        1.0
    }
}

/// Gigue « ± 20 % » dérivée des sous-secondes de l'horloge — équivalent
/// déterministe du `random.uniform(-0.2, 0.2)` de `_apply_jitter` (aucun
/// générateur aléatoire à semer) : `0.8 + (nanos % 401) / 1000` parcourt
/// exactement [0.8 ; 1.2].
pub(crate) fn jitter_factor_from_nanos(subsec_nanos: u32) -> f64 {
    (1.0 - M2M_JITTER_RATIO) + f64::from(subsec_nanos % 401) / 1000.0
}

/// Horloge réelle (production) : UTC système + `tokio::time::sleep`.
#[derive(Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_utc(&self) -> DateTime<Utc> {
        Utc::now()
    }

    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(tokio::time::sleep(duration))
    }

    /// Gigue réelle des paliers du coupe-circuit 401, prélevée sur les
    /// sous-secondes de l'horloge système.
    fn jitter_factor(&self) -> f64 {
        jitter_factor_from_nanos(Utc::now().timestamp_subsec_nanos())
    }
}

/// Horloge virtuelle (tests) : `now` fixe au départ, avancée par
/// [`MockClock::advance`] et par chaque [`Clock::sleep`] (le sleep enregistre
/// la durée demandée — assert des backoffs — puis avance l'horloge). Gigue
/// neutre ([`Clock::jitter_factor`] = 1,0) : les durées de cooldown sont
/// exactes.
pub struct MockClock {
    state: Mutex<MockState>,
}

#[derive(Debug)]
struct MockState {
    now: DateTime<Utc>,
    sleeps: Vec<Duration>,
}

impl MockClock {
    pub fn new(start: DateTime<Utc>) -> MockClock {
        MockClock {
            state: Mutex::new(MockState {
                now: start,
                sleeps: Vec::new(),
            }),
        }
    }

    /// Avance l'horloge virtuelle (simule l'écoulement sans attendre).
    pub fn advance(&self, duration: Duration) {
        let mut state = self.lock();
        state.now += chrono::Duration::milliseconds(duration.as_millis() as i64);
    }

    /// Durées demandées à [`Clock::sleep`] depuis la création (assert tests).
    pub fn recorded_sleeps(&self) -> Vec<Duration> {
        self.lock().sleeps.clone()
    }

    pub fn now_utc_inherent(&self) -> DateTime<Utc> {
        self.lock().now
    }

    fn lock(&self) -> MutexGuard<'_, MockState> {
        // Résilient au poisoning : jamais de panic secondaire.
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl Clock for MockClock {
    fn now_utc(&self) -> DateTime<Utc> {
        self.now_utc_inherent()
    }

    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        {
            let mut state = self.lock();
            state.sleeps.push(duration);
            state.now += chrono::Duration::milliseconds(duration.as_millis() as i64);
        }
        Box::pin(async {})
    }
}

// ---------------------------------------------------------------------------
// Credentials + erreurs
// ---------------------------------------------------------------------------

/// Credentials M2M de l'app (partagées entre workers via le fichier 0600).
#[derive(Debug, Clone)]
pub struct Credentials {
    pub client_id: String,
    pub client_secret: String,
}

#[derive(Debug, thiserror::Error)]
pub enum RegistryError {
    #[error("hub injoignable : {0}")]
    HubUnreachable(String),
    #[error("register refusé par le Hub : HTTP {status}")]
    RegisterFailed { status: u16 },
    #[error("réponse Hub invalide : {0}")]
    InvalidResponse(String),
    #[error("app non enregistrée (aucune credentials disponibles)")]
    NotRegistered,
    #[error("E/S storage : {0}")]
    Io(String),
}

pub type Result<T> = std::result::Result<T, RegistryError>;

/// Credentials étendues en mémoire (version + token minté pour le register).
#[derive(Debug, Clone)]
struct StoredCredentials {
    client_id: String,
    client_secret: String,
    /// Version de l'app au dernier enregistrement effectif. `None` = fichier
    /// legacy (2 lignes) → traité comme « différente » → re-register.
    version: Option<String>,
    access_token: Option<String>,
    token_expires_at: Option<DateTime<Utc>>,
}

impl StoredCredentials {
    fn credentials(&self) -> Credentials {
        Credentials {
            client_id: self.client_id.clone(),
            client_secret: self.client_secret.clone(),
        }
    }

    fn has_identity(&self) -> bool {
        !self.client_id.is_empty() && !self.client_secret.is_empty()
    }
}

// ---------------------------------------------------------------------------
// Registry
// ---------------------------------------------------------------------------

pub struct Registry {
    config: Arc<Config>,
    storage_dir: PathBuf,
    clock: Arc<dyn Clock>,
    http: reqwest::Client,
    state: Mutex<Option<StoredCredentials>>,
    /// Ré-entrance : `register()` imbriqué saute le lock fichier — parité
    /// `_register_in_progress`. Sert aux chaînes 401/409/404 uniquement : la
    /// cascade 403 → register n'existe plus (403 SA désactivé = attente
    /// d'approbation, credentials conservées — cf. `m2m`).
    register_in_progress: AtomicBool,
    /// Lock des régénérations concurrentes — parité `_resync_lock`.
    resync_lock: tokio::sync::Mutex<()>,
    last_resync_attempt: Mutex<Option<DateTime<Utc>>>,
    resync_count: AtomicU64,
    /// Le 401 de ré-inscription a déjà été journalisé en `ERROR` (chemin «
    /// sans identifiants ») — parité `_register_401_logged` ; les répétitions
    /// passent en `DEBUG`. Réarmé quand `register()` réussit.
    register_401_logged: AtomicBool,
}

impl Registry {
    pub fn new(config: Arc<Config>) -> Registry {
        let storage_dir = select_storage_dir(resolve_storage_base());
        Registry {
            config,
            storage_dir,
            clock: Arc::new(SystemClock),
            http: build_http_client(),
            state: Mutex::new(None),
            register_in_progress: AtomicBool::new(false),
            resync_lock: tokio::sync::Mutex::new(()),
            last_resync_attempt: Mutex::new(None),
            resync_count: AtomicU64::new(0),
            register_401_logged: AtomicBool::new(false),
        }
    }

    /// Injection du dossier storage (tests / environnements pilotés).
    pub fn with_storage_dir(mut self, dir: PathBuf) -> Registry {
        self.storage_dir = dir;
        self
    }

    /// Injection de l'horloge (tests : [`MockClock`] pour les deadlines).
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Registry {
        self.clock = clock;
        self
    }

    // -- chemins -----------------------------------------------------------

    fn credentials_path(&self) -> PathBuf {
        self.storage_dir.join(CREDENTIALS_FILE_NAME)
    }

    fn lock_path(&self) -> PathBuf {
        self.storage_dir.join(REGISTER_LOCK_FILE_NAME)
    }

    // -- état --------------------------------------------------------------

    fn lock_state(&self) -> MutexGuard<'_, Option<StoredCredentials>> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_last_resync_attempt(&self) -> MutexGuard<'_, Option<DateTime<Utc>>> {
        self.last_resync_attempt
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Credentials M2M courantes (état mémoire chargé par `register`).
    pub fn credentials(&self) -> Option<Credentials> {
        self.lock_state()
            .as_ref()
            .map(StoredCredentials::credentials)
    }

    fn stored_clone(&self) -> Option<StoredCredentials> {
        self.lock_state().clone()
    }

    fn set_stored(&self, stored: StoredCredentials) {
        *self.lock_state() = Some(stored);
    }

    /// Supprime les credentials locales devenues invalides (mémoire + fichier).
    /// Parité `_clear_cached_credentials`. Utilisé par le self-heal sur 404
    /// (app supprimée côté Hub) — JAMAIS sur 403 : SA désactivé = secret
    /// valide, credentials conservées (cf. `m2m`).
    pub fn clear_credentials(&self) {
        *self.lock_state() = None;
        if let Err(err) = std::fs::remove_file(self.credentials_path()) {
            if err.kind() != std::io::ErrorKind::NotFound {
                warn!(
                    "⚠️ Impossible de supprimer {}: {err}",
                    self.credentials_path().display()
                );
            }
        }
    }

    fn invalidate_cached_token(&self) {
        if let Some(stored) = self.lock_state().as_mut() {
            debug!("🗑️ Invalidation du token actuel");
            stored.access_token = None;
            stored.token_expires_at = None;
        }
    }

    // -- fichier credentials (3 lignes, 0600) ------------------------------

    fn read_credentials_file(&self) -> Option<StoredCredentials> {
        let path = self.credentials_path();
        let Ok(content) = std::fs::read_to_string(&path) else {
            return None;
        };
        // Parité : lecture().strip().split('\n'), >= 2 lignes requises.
        let mut parts = content.trim().split('\n');
        let client_id = parts.next().unwrap_or_default().to_string();
        let client_secret = parts.next().unwrap_or_default().to_string();
        if client_id.is_empty() || client_secret.is_empty() {
            return None;
        }
        // Fichier legacy (2 lignes) : version inconnue → None → re-register.
        let version = parts
            .next()
            .filter(|v| !v.is_empty())
            .map(|v| v.to_string());
        Some(StoredCredentials {
            client_id,
            client_secret,
            version,
            access_token: None,
            token_expires_at: None,
        })
    }

    fn load_credentials_from_file(&self) -> bool {
        let Some(stored) = self.read_credentials_file() else {
            return false;
        };
        debug!(
            "📂 Credentials chargés depuis {}",
            self.credentials_path().display()
        );
        self.set_stored(stored);
        true
    }

    /// Credentials du fichier partagé quand elles diffèrent de la mémoire —
    /// mémoire vide ou `client_secret` différent. `None` si le fichier est
    /// absent, illisible ou identique à la mémoire.
    fn changed_shared_credentials(&self) -> Option<StoredCredentials> {
        let shared = self.read_credentials_file()?;
        let differs = self
            .stored_clone()
            .map(|current| shared.client_secret != current.client_secret)
            .unwrap_or(true);
        differs.then_some(shared)
    }

    /// Adoption locale, sans appel réseau — parité
    /// `adopt_shared_credentials_if_changed` : relit le fichier partagé et
    /// l'adopte quand la mémoire est vide ou que son secret diffère. Rend
    /// `false` sans rien toucher sinon (fichier absent, illisible, inchangé).
    /// Ne pose aucun horodatage de tentative de resync : aucune tentative
    /// réseau n'a lieu.
    pub(crate) fn adopt_shared_credentials_if_changed(&self) -> bool {
        let Some(shared) = self.changed_shared_credentials() else {
            return false;
        };
        self.set_stored(shared);
        let count = self.resync_count.fetch_add(1, Ordering::SeqCst) + 1;
        info!(
            "🔁 Credentials adoptées depuis le fichier partagé pour '{}' (resync #{count}) — \
             sans appel réseau",
            self.config.app_slug
        );
        true
    }

    fn save_credentials_to_file(&self, stored: &StoredCredentials) {
        let path = self.credentials_path();
        if let Err(err) = std::fs::create_dir_all(&self.storage_dir) {
            warn!(
                "⚠️ Impossible de créer {}: {err}",
                self.storage_dir.display()
            );
            return;
        }
        let write = || -> std::io::Result<()> {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            // Écriture atomique : tmp `<cible>.tmp.<pid>.<uuid4>` dans le
            // MÊME répertoire, puis rename (remplacement POSIX atomique même
            // FS) — un lecteur concurrent (autre instance sur le volume
            // partagé) ne voit jamais un fichier tronqué/moitié-écrit, et un
            // writer concurrent (pid égal inter-conteneurs) ne peut pas
            // intercaler son contenu. Parité os.open(tmp, 0o600) +
            // os.replace(tmp, cible) du socle Python.
            let tmp = atomic_tmp_path(&path);
            let write_result = (|| -> std::io::Result<()> {
                // mode 0600 posé DÈS la création du tmp (pas de fenêtre 0644).
                let mut file = std::fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode(0o600)
                    .open(&tmp)?;
                // 3e ligne = version au moment de l'enregistrement effectif.
                write!(
                    file,
                    "{}\n{}\n{}",
                    stored.client_id,
                    stored.client_secret,
                    stored.version.clone().unwrap_or_default()
                )?;
                file.sync_all().ok();
                drop(file);
                std::fs::rename(&tmp, &path)?;
                Ok(())
            })();
            // Purge du tmp sur TOUT échec (ouverture, écriture, rename) —
            // jamais de résidu (revue : purge pas seulement sur rename).
            if write_result.is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
            write_result
        };
        match write() {
            Ok(()) => debug!(
                "💾 Credentials sauvegardés dans {} (mode 0600)",
                path.display()
            ),
            Err(err) => warn!("⚠️ Impossible de sauvegarder les credentials: {err}"),
        }
    }

    fn load_credentials_from_env(&self) -> bool {
        // Déploiements pilotés : M2M_CLIENT_ID/M2M_CLIENT_SECRET dans l'env.
        let (Some(client_id), Some(client_secret)) =
            (&self.config.m2m_client_id, &self.config.m2m_client_secret)
        else {
            return false;
        };
        info!("🔑 Credentials M2M chargés depuis l'environnement");
        // Version inconnue → le register complet (rotation M2M) s'exécutera.
        let stored = StoredCredentials {
            client_id: client_id.clone(),
            client_secret: client_secret.clone(),
            version: None,
            access_token: None,
            token_expires_at: None,
        };
        self.save_credentials_to_file(&stored);
        self.set_stored(stored);
        true
    }

    // -- register ----------------------------------------------------------

    /// Auto-enregistrement auprès du Hub. À appeler au démarrage de l'app.
    ///
    /// Ordre de résolution (parité `register()`) :
    /// 1. ré-entrance → recharger le fichier / register direct ;
    /// 2. credentials fichier partagé — version ≠ → re-register complet,
    ///    version = → réutilisation sans appel réseau ;
    /// 3. override env `M2M_CLIENT_ID`/`M2M_CLIENT_SECRET` ;
    /// 4. lock fichier flock (attente d'un autre worker éventuel) puis
    ///    enregistrement réel [`Registry::do_register`].
    ///
    /// Un register réussi réarme le journal du 401 de ré-inscription
    /// (`register_401_logged`) : le prochain 401 se journalise de
    /// nouveau en `ERROR` (nouvel incident, nouveau diagnostic lisible).
    pub async fn register(&self) -> Result<Credentials> {
        let result = self.register_inner().await;
        if result.is_ok() {
            self.register_401_logged.store(false, Ordering::SeqCst);
        }
        result
    }

    /// Corps de [`Registry::register`] (voir son ordre de résolution).
    async fn register_inner(&self) -> Result<Credentials> {
        // Appel ré-entrant : pas de lock (chaînes 401/409/404 — la cascade 403
        // → réenregistrement n'existe plus).
        if self.register_in_progress.load(Ordering::SeqCst) {
            if self.load_credentials_from_file() {
                if let Some(stored) = self.stored_clone() {
                    return Ok(stored.credentials());
                }
            }
            return self.do_register().await;
        }

        // Credentials partagées (autre worker / run précédent).
        if self.load_credentials_from_file() {
            let stored = self.stored_clone().expect("état chargé juste au-dessus");
            // Des credentials présents ≠ « version à jour déclarée au hub » :
            // montée de version → re-register complet (rotation M2M).
            if stored.version.as_deref() != Some(self.config.app_version().as_str()) {
                info!(
                    "🔁 Version changée depuis le dernier enregistrement ({} → {}) : \
                     ré-enregistrement complet (rotation M2M)",
                    stored.version.as_deref().unwrap_or("inconnue"),
                    self.config.app_version()
                );
                return self.do_register().await;
            }
            // NB parité : le socle pousse ici dépendances + is_shared ;
            // en Rust l'app invoque explicitement `push_depends` (etc.).
            return Ok(stored.credentials());
        }

        // Fallback env (déploiements pilotés) → register complet pour la version.
        if self.load_credentials_from_env() {
            return self.do_register().await;
        }

        // Lock fichier anti-registrations concurrentes (multi-workers).
        let _lock_guard = self.acquire_register_lock().await;

        // On a le lock : dernière vérification (un autre worker a pu finir).
        if self.load_credentials_from_file() {
            let stored = self.stored_clone().expect("état chargé");
            if stored.version.as_deref() == Some(self.config.app_version().as_str()) {
                return Ok(stored.credentials());
            }
        }

        self.register_in_progress.store(true, Ordering::SeqCst);
        let result = self.do_register().await;
        self.register_in_progress.store(false, Ordering::SeqCst);
        result
    }

    /// flock `storage/.hub_register.lock` : essai non-bloquant → attente 2 s →
    /// reload credentials → lock bloquant (parité flock LOCK_EX|LOCK_NB puis
    /// LOCK_EX). Sans filesystem lockable, on continue sans lock (parité
    /// `HAS_FCNTL = False`).
    async fn acquire_register_lock(&self) -> RegisterLockGuard {
        let file = match std::fs::OpenOptions::new()
            .create(true)
            // Fichier de lock : jamais vidé, un éventuel contenu est préservé
            // (le comportement par défaut, rendu explicite).
            .truncate(false)
            .write(true)
            .read(true)
            .open(self.lock_path())
        {
            Ok(file) => file,
            Err(err) => {
                warn!(
                    "⚠️ Lock register indisponible ({}): {err}",
                    self.lock_path().display()
                );
                return RegisterLockGuard { file: None };
            }
        };
        match file.try_lock_exclusive() {
            Ok(()) => RegisterLockGuard { file: Some(file) },
            Err(_) => {
                info!("⏳ Enregistrement en cours par un autre worker, attente…");
                tokio::time::sleep(Duration::from_secs(2)).await;
                match file.lock_exclusive() {
                    Ok(()) => RegisterLockGuard { file: Some(file) },
                    Err(err) => {
                        warn!("⚠️ flock register impossible: {err} — continuation sans lock");
                        RegisterLockGuard { file: None }
                    }
                }
            }
        }
    }

    /// Enregistrement réel : payload exact (ordre preserve_order), mint SA
    /// préalable si credentials locales (mode enforced), 200+secret → fichier
    /// 0600 ; 409 / 200-sans-secret → chaîne self-heal complète
    /// [`Registry::recover_credentials`] (parité L588-604).
    async fn do_register(&self) -> Result<Credentials> {
        let payload = self.register_payload();
        let url = format!("{}/api/apps/register", self.config.hub_api_internal_url());

        // Credentials locales présentes → minter un token SA avant le register
        // (Hub enforced) ; en cas d'échec le register partira sans token
        // (fallback legacy, toléré en mode compat).
        if self
            .stored_clone()
            .map(|stored| stored.has_identity())
            .unwrap_or(false)
        {
            self.mint_access_token().await;
        }

        let mut request = self
            .http
            .post(&url)
            // Marqueur idempotent : le Hub conserve le secret si la preuve M2M
            // du token est valide (voir REGISTER_IDEMPOTENT_HEADER).
            .header(REGISTER_IDEMPOTENT_HEADER, "1")
            .json(&serde_json::Value::Object(payload));
        if let Some(token) = self.stored_clone().and_then(|s| s.access_token) {
            request = request.header("Authorization", format!("Bearer {token}"));
        }

        let response = match request.send().await {
            Ok(response) => response,
            Err(err) => {
                error!(
                    "❌ Impossible de contacter le Hub via {}: {err}",
                    self.config.hub_api_internal_url()
                );
                return Err(RegistryError::HubUnreachable(err.to_string()));
            }
        };
        let status = response.status().as_u16();
        if status != 200 && status != 409 {
            let body = response.text().await.unwrap_or_default();
            let message = format!(
                "❌ Échec enregistrement Hub: {status} - {}",
                truncate_chars(&body, 200)
            );
            // Ré-inscription refusée (401 « Token M2M requis pour réinscrire
            // cette application ») : une seule ligne ERROR, les répétitions en
            // DEBUG — parité `_register_401_logged` (chemin « sans
            // identifiants », la boucle de reconnexion backoffe). Les autres
            // statuts restent en ERROR.
            if status == 401 && self.register_401_logged.swap(true, Ordering::SeqCst) {
                debug!("{message}");
            } else {
                error!("{message}");
            }
            return Err(RegistryError::RegisterFailed { status });
        }

        if status == 409 {
            info!("Application déjà enregistrée, récupération des credentials…");
            return Box::pin(self.recover_credentials()).await;
        }

        let data: serde_json::Value = match response.json().await {
            Ok(data) => data,
            Err(err) => return Err(RegistryError::InvalidResponse(format!("register: {err}"))),
        };

        // Register idempotent : le Hub confirme l'identité SANS rotation
        // (`secret_rotated:false`, sans secret) → conserver les credentials
        // mémoire telles quelles — AUCUN save, AUCUN recover.
        if data.get("secret_rotated").and_then(|v| v.as_bool()) == Some(false) {
            if let Some(stored) = self.stored_clone().filter(|s| s.has_identity()) {
                info!(
                    "✅ Register idempotent — secret conservé (aucune rotation, slug: {})",
                    self.config.app_slug
                );
                return Ok(stored.credentials());
            }
            warn!(
                "⚠️ Register idempotent sans credentials locales — \
                 chaîne de récupération"
            );
        }

        let creds = data
            .get("credentials")
            .filter(|c| c.is_object())
            .cloned()
            .unwrap_or_else(|| data.clone());
        let is_new = data.get("is_new").and_then(|v| v.as_bool()).unwrap_or(true);
        let client_id = creds
            .get("client_id")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let client_secret = creds.get("client_secret").and_then(|v| v.as_str());

        // 200 sans secret (app existante) → chaîne self-heal complète.
        let Some(client_secret) = client_secret else {
            info!("Register 200 sans client_secret — chaîne de récupération…");
            return Box::pin(self.recover_credentials()).await;
        };

        let stored = StoredCredentials {
            client_id,
            client_secret: client_secret.to_string(),
            version: Some(self.config.app_version()),
            access_token: None,
            token_expires_at: None,
        };
        self.save_credentials_to_file(&stored);
        self.set_stored(stored.clone());
        info!(
            "✅ Application '{}' {} au Hub",
            self.config.app_slug,
            if is_new {
                "enregistrée"
            } else {
                "reconnectée"
            }
        );
        Ok(stored.credentials())
    }

    /// Payload register exact — ordre des champs via serde_json
    /// `preserve_order` (contrainte plan) :
    /// `{slug, name, description, api_port, frontend_port, is_shared, version,
    /// custom_host[, frontend_https_port si HTTPS_ENABLED && FRONTEND_HTTPS_PORT]}`.
    fn register_payload(&self) -> serde_json::Map<String, serde_json::Value> {
        let cfg = &self.config;
        use serde_json::Value;
        let mut payload = serde_json::Map::new();
        payload.insert("slug".to_string(), Value::String(cfg.app_slug.clone()));
        payload.insert("name".to_string(), Value::String(cfg.app_name.clone()));
        payload.insert(
            "description".to_string(),
            Value::String(cfg.app_description.clone()),
        );
        payload.insert("api_port".to_string(), serde_json::json!(cfg.api_port));
        payload.insert(
            "frontend_port".to_string(),
            serde_json::json!(cfg.frontend_port),
        );
        payload.insert("is_shared".to_string(), serde_json::json!(cfg.is_shared));
        payload.insert("version".to_string(), Value::String(cfg.app_version()));
        // IP de l'app (APP_HOST sinon HUB_HOST sinon IP détectée) — le Hub
        // construit les URLs dynamiques à partir de custom_host.
        payload.insert("custom_host".to_string(), Value::String(cfg.app_host()));
        if cfg.https_enabled && cfg.frontend_https_port.is_some() {
            payload.insert(
                "frontend_https_port".to_string(),
                serde_json::json!(cfg.frontend_https_port),
            );
        }
        payload
    }

    // -- self-heal -----------------------------------------------------------

    /// Fallback self-service legacy : `POST /api/apps/me/regenerate-secret`
    /// avec headers `X-Slug` (+ `X-Client-ID` si credentials connues). Parité
    /// `_recover_credentials_legacy` : uniquement atteint quand le re-register
    /// TRUSTED répond 200 sans client_secret (Hub legacy sans rotation).
    async fn recover_via_regenerate_secret(&self) -> Result<Credentials> {
        let url = format!(
            "{}/api/apps/me/regenerate-secret",
            self.config.hub_api_internal_url()
        );
        let existing_client_id = self.stored_clone().map(|s| s.client_id);
        let mut request = self
            .http
            .post(&url)
            .header("X-Slug", self.config.app_slug.clone());
        if let Some(client_id) = &existing_client_id {
            request = request.header("X-Client-ID", client_id.clone());
        }
        info!(
            "🔄 Appel Hub: POST /api/apps/me/regenerate-secret (slug: {})",
            self.config.app_slug
        );

        let response = request.send().await.map_err(|err| {
            error!(
                "❌ Erreur regenerate-secret via {}: {err}",
                self.config.hub_api_internal_url()
            );
            RegistryError::HubUnreachable(err.to_string())
        })?;
        let status = response.status().as_u16();
        if status != 200 {
            let body = response.text().await.unwrap_or_default();
            error!(
                "❌ regenerate-secret impossible: {status} - {}",
                truncate_chars(&body, 200)
            );
            return Err(RegistryError::RegisterFailed { status });
        }

        let data: serde_json::Value = response
            .json()
            .await
            .map_err(|err| RegistryError::InvalidResponse(format!("regenerate-secret: {err}")))?;
        let creds = data
            .get("credentials")
            .filter(|c| c.is_object())
            .cloned()
            .unwrap_or_else(|| data.clone());
        let Some(client_secret) = creds.get("client_secret").and_then(|v| v.as_str()) else {
            error!("❌ regenerate-secret n'a pas retourné de client_secret");
            return Err(RegistryError::InvalidResponse(
                "regenerate-secret sans client_secret".to_string(),
            ));
        };
        let client_id = creds
            .get("client_id")
            .and_then(|v| v.as_str())
            .map(|v| v.to_string())
            .or(existing_client_id)
            .unwrap_or_default();

        let stored = StoredCredentials {
            client_id,
            client_secret: client_secret.to_string(),
            version: Some(self.config.app_version()),
            access_token: None,
            token_expires_at: None,
        };
        self.save_credentials_to_file(&stored);
        self.set_stored(stored.clone());
        // Bookkeeping resync (parité : last_resync_attempt + compteur).
        *self
            .last_resync_attempt
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(self.clock.now_utc());
        let count = self.resync_count.fetch_add(1, Ordering::SeqCst) + 1;
        info!(
            "✅ Credentials récupérés pour '{}' (resync #{count})",
            self.config.app_slug
        );
        Ok(stored.credentials())
    }

    /// Resync automatique avec son issue détaillée ([`ResyncOutcome`]) : seul
    /// point d'entrée de la récupération offert à `m2m`, qui garde le
    /// coupe-circuit avant de l'appeler. Parité `_auto_resync` (throttle de
    /// 30 s, invalidation du token, puis [`Registry::recover_credentials`]) ;
    /// le booléen historique n'a pas d'équivalent Rust : `m2m` consomme
    /// directement l'issue détaillée.
    pub(crate) async fn auto_resync_detailed(&self) -> ResyncOutcome {
        if let Some(last) = *self.lock_last_resync_attempt() {
            let elapsed_ms = (self.clock.now_utc() - last).num_milliseconds();
            if elapsed_ms < RESYNC_COOLDOWN_SECONDS * 1000 {
                warn!(
                    "⚠️ Resync ignoré (dernier il y a {}s, cooldown 30s)",
                    elapsed_ms / 1000
                );
                return ResyncOutcome::Throttled;
            }
        }
        warn!("🔄 Secret invalide détecté, resynchronisation automatique…");
        self.invalidate_cached_token();
        match self.recover_credentials().await {
            Ok(_) => ResyncOutcome::Recovered,
            Err(err) => {
                // Resync tenté et en échec : poser l'horodatage de tentative,
                // le cooldown de 30 s s'applique enfin (il n'était posé que
                // sur un succès — le chemin en échec repartait à chaque appel).
                *self.lock_last_resync_attempt() = Some(self.clock.now_utc());
                match err {
                    RegistryError::HubUnreachable(_) => ResyncOutcome::Unreachable,
                    RegistryError::RegisterFailed { status: 401 } => ResyncOutcome::Refused,
                    _ => ResyncOutcome::Failed,
                }
            }
        }
    }

    /// Self-heal trusted : ré-enregistrement complet (`POST /api/apps/register`)
    /// — le Hub fait tourner le secret si le SA existe. 200 sans secret →
    /// fallback legacy regenerate-secret ; 404 → purge + register frais.
    /// Parité `_recover_credentials`.
    ///
    /// Réservée à la caisse : elle refait la ré-inscription sans la garde du
    /// coupe-circuit de l'impasse 401 ni le throttle de 30 s, qui vivent en
    /// amont ([`Registry::auto_resync_detailed`], sous la garde de `M2M`) —
    /// publique, elle contournerait le coupe-circuit. Ne pas repasser cette
    /// méthode `pub`.
    ///
    /// Anti-course multi-instances : sous `resync_lock` ET après acquisition du
    /// flock fichier, RELIRE le fichier credentials partagé ; si le
    /// `client_secret` lu diffère de celui détenu en mémoire (une autre
    /// instance a resync avant nous), ADOPTER les credentials du fichier sans
    /// AUCUN appel réseau (le re-register ré-émettrait un secret et
    /// invaliderait l'autre instance). Sinon (fichier = mémoire = secret
    /// périmé) → chaîne actuelle de rotation.
    pub(crate) async fn recover_credentials(&self) -> Result<Credentials> {
        // Lock anti-régénérations concurrentes (parité _resync_lock).
        let _guard = self.resync_lock.lock().await;
        debug!("🔐 Lock acquis pour régénération des credentials");

        // flock `storage/.hub_register.lock` : sérialise les resyncs des
        // instances partageant le volume (la 2ᵉ relit le fichier APRÈS la 1ᵉʳᵉ
        // et adopte). Skippé en cascade register()→do_register→recover : le
        // lock fichier est déjà détenu par l'appelant (flag ré-entrance).
        let _file_lock = if self.register_in_progress.load(Ordering::SeqCst) {
            None
        } else {
            Some(self.acquire_register_lock().await)
        };

        // Adoption sans réseau : le fichier partagé contient des credentials
        // plus fraîches que la mémoire (autre instance a resync avant nous,
        // ou mémoire vide + fichier présent).
        if let Some(shared) = self.changed_shared_credentials() {
            info!(
                "🔁 Credentials plus récentes détectées dans le fichier partagé \
                 — adoption sans appel réseau (slug: {})",
                self.config.app_slug
            );
            self.set_stored(shared);
            *self.lock_last_resync_attempt() = Some(self.clock.now_utc());
            let count = self.resync_count.fetch_add(1, Ordering::SeqCst) + 1;
            info!(
                "✅ Credentials adoptées depuis le fichier partagé pour '{}' (resync #{count})",
                self.config.app_slug
            );
            return Ok(self.stored_clone().expect("état adopté").credentials());
        }

        let payload = self.register_payload();
        let url = format!("{}/api/apps/register", self.config.hub_api_internal_url());
        // Parité : minter un token SA si possible (mode enforced) — un échec
        // silencieux laisse partir le register sans token.
        self.mint_access_token().await;
        let mut request = self
            .http
            .post(&url)
            // Marqueur idempotent (chaque POST register) : un Hub récent
            // répond sans rotation si le token SA prouve l'identité.
            .header(REGISTER_IDEMPOTENT_HEADER, "1")
            .json(&serde_json::Value::Object(payload));
        if let Some(token) = self.stored_clone().and_then(|s| s.access_token) {
            request = request.header("Authorization", format!("Bearer {token}"));
        }
        info!(
            "🔄 Appel Hub: POST /api/apps/register (self-healing, slug: {})",
            self.config.app_slug
        );

        let response = match request.send().await {
            Ok(response) => response,
            Err(err) => {
                error!(
                    "❌ Erreur récupération credentials via {}: {err}",
                    self.config.hub_api_internal_url()
                );
                return Err(RegistryError::HubUnreachable(err.to_string()));
            }
        };
        let status = response.status().as_u16();
        if status == 404 {
            warn!(
                "⚠️ Application '{}' introuvable sur le Hub, réinscription avec \
                 suppression du cache local",
                self.config.app_slug
            );
            self.clear_credentials();
            return self.do_register().await;
        }
        if status != 200 {
            let body = response.text().await.unwrap_or_default();
            // 401 « Token M2M requis pour réinscrire cette application » :
            // signature de l'impasse (jeton 401 puis ré-inscription refusée),
            // qui se répète à chaque tentative du coupe-circuit. Le `ERROR` de
            // la signature est porté par `m2m` (un seul par épisode, cf.
            // `M2M::log_dead_end`) — ici en `DEBUG`, comme le chemin « sans
            // identifiants ». Les autres statuts restent en `ERROR`.
            if status == 401 {
                debug!(
                    "❌ Impossible de récupérer les credentials: {status} - {}",
                    truncate_chars(&body, 200)
                );
            } else {
                error!(
                    "❌ Impossible de récupérer les credentials: {status} - {}",
                    truncate_chars(&body, 200)
                );
            }
            return Err(RegistryError::RegisterFailed { status });
        }

        let data: serde_json::Value = response
            .json()
            .await
            .map_err(|err| RegistryError::InvalidResponse(format!("recover: {err}")))?;
        let creds = data
            .get("credentials")
            .filter(|c| c.is_object())
            .cloned()
            .unwrap_or_else(|| data.clone());

        // Register idempotent (chaîne self-heal avec preuve M2M valide) : le
        // Hub n'a PAS fait tourner le secret → conserver les credentials
        // mémoire — AUCUN save, aucun fallback regenerate-secret.
        if data.get("secret_rotated").and_then(|v| v.as_bool()) == Some(false) {
            if let Some(stored) = self.stored_clone().filter(|s| s.has_identity()) {
                info!(
                    "✅ Register idempotent — secret conservé (aucune rotation, slug: {})",
                    self.config.app_slug
                );
                *self
                    .last_resync_attempt
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(self.clock.now_utc());
                return Ok(stored.credentials());
            }
            warn!(
                "⚠️ Register idempotent sans credentials locales — \
                 fallback regenerate-secret"
            );
        }

        let Some(client_secret) = creds.get("client_secret").and_then(|v| v.as_str()) else {
            warn!(
                "⚠️ Register 200 sans client_secret (Hub legacy sans rotation) — \
                 fallback regenerate-secret"
            );
            return self.recover_via_regenerate_secret().await;
        };
        let stored = StoredCredentials {
            client_id: creds
                .get("client_id")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
            client_secret: client_secret.to_string(),
            version: Some(self.config.app_version()),
            access_token: None,
            token_expires_at: None,
        };
        self.save_credentials_to_file(&stored);
        self.set_stored(stored.clone());
        *self
            .last_resync_attempt
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(self.clock.now_utc());
        let count = self.resync_count.fetch_add(1, Ordering::SeqCst) + 1;
        info!(
            "✅ Credentials récupérés via register pour '{}' (resync #{count})",
            self.config.app_slug
        );
        Ok(stored.credentials())
    }

    // -- mint token SA (parité _mint_access_token) --------------------------

    /// Mint un token client_credentials à partir des credentials locales,
    /// AVANT le POST register (le Hub n'accepte un token SA que dans ce cas
    /// pour baser l'app en mode enforced). Ne déclenche JAMAIS register(). En
    /// cas d'échec → `None` (register sans token, toléré en mode compat).
    async fn mint_access_token(&self) -> Option<String> {
        let stored = self.stored_clone()?;
        if !stored.has_identity() {
            return None;
        }
        // Token en cache encore valide (marge 2 min) → réutiliser tel quel.
        let now = self.clock.now_utc();
        if let (Some(token), Some(expires_at)) = (&stored.access_token, stored.token_expires_at) {
            if now < expires_at - chrono::Duration::minutes(TOKEN_CACHE_MARGIN_MINUTES) {
                return Some(token.clone());
            }
        }

        let url = format!("{}/api/auth/token", self.config.hub_api_internal_url());
        let response = match self
            .http
            .post(&url)
            .form(&[
                ("grant_type", "client_credentials"),
                ("client_id", stored.client_id.as_str()),
                ("client_secret", stored.client_secret.as_str()),
            ])
            .send()
            .await
        {
            Ok(response) => response,
            Err(err) => {
                warn!("⚠️ Mint token M2M impossible — register sans token ({err})");
                return None;
            }
        };
        if response.status().as_u16() != 200 {
            warn!(
                "⚠️ Mint token M2M refusé ({}) — register sans token (fallback legacy)",
                response.status().as_u16()
            );
            return None;
        }
        let data: serde_json::Value = match response.json().await {
            Ok(data) => data,
            Err(err) => {
                warn!("⚠️ Mint token M2M: réponse illisible ({err})");
                return None;
            }
        };
        let token = data
            .get("access_token")
            .and_then(|v| v.as_str())?
            .to_string();
        let expires_at = parse_expires_at(&data, now);
        if let Some(current) = self.lock_state().as_mut() {
            current.access_token = Some(token.clone());
            current.token_expires_at = Some(expires_at);
        }
        info!("🔑 Token M2M minté pour l'enregistrement (mode enforced)");
        Some(token)
    }

    // -- push_depends --------------------------------------------------------

    /// Envoie le depends.yaml au Hub (`POST /api/apps/dependencies`, body
    /// `{"depends_on": [...]}`, Bearer token M2M minté + `X-Slug`). Fichier
    /// absent/corrompu → no-op `Ok(())` (parité `_load_depends_yaml` :
    /// l'app doit démarrer même avec un depends.yaml corrompu).
    pub async fn push_depends(&self, path: &Path) -> Result<()> {
        let deps = load_depends_yaml(path);
        if deps.is_empty() {
            debug!("depends.yaml absent ou vide — rien à pousser au hub");
            return Ok(());
        }
        let token = self
            .mint_access_token()
            .await
            .ok_or(RegistryError::NotRegistered)?;
        let url = format!(
            "{}/api/apps/dependencies",
            self.config.hub_api_internal_url()
        );
        let response = self
            .http
            .post(&url)
            .header("Authorization", format!("Bearer {token}"))
            .header("X-Slug", self.config.app_slug.clone())
            .json(&serde_json::json!({ "depends_on": deps }))
            .send()
            .await
            .map_err(|err| RegistryError::HubUnreachable(err.to_string()))?;
        let status = response.status().as_u16();
        if status != 200 {
            return Err(RegistryError::RegisterFailed { status });
        }
        info!("📦 Dépendances envoyées au hub");
        Ok(())
    }

    // -- boucle de fond ------------------------------------------------------

    /// Boucle de register au démarrage : tentative immédiate, puis backoff
    /// 1/2/4… s plafonné à 60 s jusqu'au succès ou au shutdown. Ne panic
    /// jamais (toutes les erreurs sont journalisées et absorbées).
    pub async fn run_register_loop(&self, mut shutdown: tokio::sync::watch::Receiver<bool>) {
        let mut backoff_secs: u64 = 1;
        loop {
            if *shutdown.borrow_and_update() {
                info!("Boucle register : arrêt demandé avant tentative");
                return;
            }
            match self.register().await {
                Ok(_) => {
                    info!("✅ Enregistrement Hub réussi — boucle register terminée");
                    return;
                }
                Err(err) => {
                    warn!("⏳ Register échoué ({err}) — nouvelle tentative dans {backoff_secs}s");
                }
            }
            tokio::select! {
                () = self.clock.sleep(Duration::from_secs(backoff_secs)) => {}
                changed = shutdown.changed() => {
                    // Sender droppé ou flag posé → arrêt propre.
                    if changed.is_err() || *shutdown.borrow_and_update() {
                        return;
                    }
                }
            }
            backoff_secs = backoff_secs.saturating_mul(2).min(60);
        }
    }
}

/// RAII du lock register : unlock flock + fermeture du fichier au drop.
struct RegisterLockGuard {
    file: Option<std::fs::File>,
}

impl Drop for RegisterLockGuard {
    fn drop(&mut self) {
        if let Some(file) = &mut self.file {
            let _ = file.unlock();
            // Fermeture par drop de `file`.
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Chemin tmp unique pour écriture atomique : `<cible>.tmp.<pid>.<uuid4>`.
/// Le pid seul ne suffit PAS entre conteneurs (namespaces séparés : des pids
/// ÉGAUX au boot simultané — précisément le scénario cible — ouvriraient le
/// même tmp en create+truncate → contenu intercalé → rename d'un fichier
/// déchiré) : le composant uuid4 hex 32 rend le tmp introuvable par un
/// writer concurrent même à pid égal. Format PARITAIRE avec le socle Python
/// (`f"{name}.tmp.{os.getpid()}.{uuid.uuid4().hex}"`) — parité
/// `Uuid::new_v4().simple()` = 32 hex sans tirets.
pub(crate) fn atomic_tmp_path(target: &Path) -> PathBuf {
    let mut tmp_name = target.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(format!(
        ".tmp.{}.{}",
        std::process::id(),
        Uuid::new_v4().simple()
    ));
    target.with_file_name(tmp_name)
}

/// Dossier storage de base : `HUB_CLIENT_STORAGE_DIR` si défini et non vide
/// (surcharge déploiement — volume partagé multi-instances), sinon
/// `/app/storage` (défaut conteneur inchangé). Parité
/// `_select_storage_dir(Path(os.environ.get("HUB_CLIENT_STORAGE_DIR")
/// or "/app/storage"))`. La probe d'écriture + fallback `/tmp` restent dans
/// [`select_storage_dir`] — toujours passer par
/// `select_storage_dir(resolve_storage_base())`.
pub fn resolve_storage_base() -> PathBuf {
    match std::env::var("HUB_CLIENT_STORAGE_DIR") {
        Ok(dir) if !dir.is_empty() => {
            info!("📁 Storage dir depuis HUB_CLIENT_STORAGE_DIR: {dir}");
            PathBuf::from(dir)
        }
        _ => PathBuf::from(DEFAULT_STORAGE_DIR),
    }
}

/// Dossier storage utilisable : `primary` si un fichier peut réellement y être
/// créé, sinon `/tmp` (probe réel — mkdir seul ne détecte PAS un répertoire
/// existant non accessible en écriture). Parité `_select_storage_dir`.
pub fn select_storage_dir(primary: PathBuf) -> PathBuf {
    if std::fs::create_dir_all(&primary).is_ok() {
        let probe = primary.join(format!(".storage_probe_{}", std::process::id()));
        if let Ok(file) = std::fs::File::create(&probe) {
            drop(file);
            let _ = std::fs::remove_file(&probe);
            return primary;
        }
    }
    warn!(
        "⚠️ {} inaccessible en écriture, fallback vers /tmp",
        primary.display()
    );
    PathBuf::from("/tmp")
}

/// Client HTTP partagé : TLS rustls (pas de native-tls), gzip, timeout défaut
/// 10 s (parité `httpx.AsyncClient(timeout=10.0)` ; chaque appel passe son
/// timeout explicite via `.timeout()`).
pub(crate) fn build_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .use_rustls_tls()
        .gzip(true)
        .timeout(Duration::from_secs(10))
        .build()
        .expect("client reqwest (rustls) — configuration statique valide")
}

/// `expires_at` ISO du Hub → `DateTime<Utc>` ; absent/illisible → fallback
/// now + 28 min (parité `get_m2m_token`/`_mint_access_token`).
pub fn parse_expires_at(data: &serde_json::Value, now: DateTime<Utc>) -> DateTime<Utc> {
    let fallback = || now + chrono::Duration::minutes(TOKEN_EXPIRY_FALLBACK_MINUTES);
    let Some(raw) = data.get("expires_at").and_then(|v| v.as_str()) else {
        return fallback();
    };
    // Parité : replace("Z", "+00:00") puis fromisoformat ; RFC 3339 accepte
    // aussi « Z » nativement — les deux formes passent.
    match DateTime::parse_from_rfc3339(&raw.replace('Z', "+00:00")) {
        Ok(parsed) => parsed.with_timezone(&Utc),
        Err(_) => {
            warn!("⚠️ expires_at illisible ({raw}) — fallback 28 min");
            fallback()
        }
    }
}

/// depends.yaml → liste brute d'entrées `[{"slug": "X", "note": "..."}]`.
/// Jamais d'exception (parité `_load_depends_yaml`).
fn load_depends_yaml(path: &Path) -> Vec<serde_json::Value> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    match serde_yaml::from_str::<serde_json::Value>(&text) {
        Ok(value) => value
            .get("depends_on")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default(),
        Err(err) => {
            warn!("⚠️ depends.yaml illisible ({}): {err}", path.display());
            Vec::new()
        }
    }
}

/// Troncature par caractères (parité `text[:200]` / `[:500]` Python).
pub(crate) fn truncate_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixed_epoch() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .expect("epoch fixe")
            .with_timezone(&Utc)
    }

    #[tokio::test]
    async fn test_mock_clock_sleep_advances_and_records() {
        let clock = MockClock::new(fixed_epoch());
        assert_eq!(clock.now_utc(), fixed_epoch());
        clock.sleep(Duration::from_secs(30)).await;
        assert_eq!(
            clock.now_utc(),
            fixed_epoch() + chrono::Duration::seconds(30)
        );
        assert_eq!(clock.recorded_sleeps(), vec![Duration::from_secs(30)]);
    }

    #[test]
    fn test_jitter_factor_stays_within_20_percent() {
        // Parité _apply_jitter : palier × (1 ± _M2M_JITTER_RATIO), soit 12 s
        // et 18 s pour un palier de 15 s. La gigue dérivée des sous-secondes
        // de l'horloge couvre exactement [0.8 ; 1.2], modulo 401.
        assert!((jitter_factor_from_nanos(0) - 0.8).abs() < 1e-9);
        assert!((jitter_factor_from_nanos(400) - 1.2).abs() < 1e-9);
        assert!(
            (jitter_factor_from_nanos(401) - 0.8).abs() < 1e-9,
            "modulo 401"
        );
        for nanos in [0u32, 1, 200, 400, 999_999_999] {
            let factor = jitter_factor_from_nanos(nanos);
            assert!(
                (0.8..=1.2 + 1e-9).contains(&factor),
                "facteur hors ± 20 % : {factor}"
            );
        }
        // Horloge réelle : la gigue vit sur SystemClock.
        let factor = SystemClock.jitter_factor();
        assert!(
            (0.8..=1.2 + 1e-9).contains(&factor),
            "SystemClock : {factor}"
        );
    }

    #[test]
    fn test_mock_clock_jitter_is_neutral() {
        // Les assertions chiffrées (paliers exacts) exigent une gigue neutre
        // sur l'horloge de test : la gigue réelle est portée par SystemClock.
        assert_eq!(MockClock::new(fixed_epoch()).jitter_factor(), 1.0);
    }

    #[test]
    fn test_parse_expires_at_fallback_28min() {
        let parsed = parse_expires_at(
            &serde_json::json!({"expires_at": "2026-01-01T01:00:00Z"}),
            fixed_epoch(),
        );
        assert_eq!(parsed, fixed_epoch() + chrono::Duration::hours(1));
        // Absent → fallback now + 28 min.
        let fallback = parse_expires_at(&serde_json::json!({}), fixed_epoch());
        assert_eq!(fallback, fixed_epoch() + chrono::Duration::minutes(28));
        // Illisible → fallback.
        let bad = parse_expires_at(
            &serde_json::json!({"expires_at": "pas-une-date"}),
            fixed_epoch(),
        );
        assert_eq!(bad, fixed_epoch() + chrono::Duration::minutes(28));
    }

    #[test]
    fn test_atomic_tmp_path_unique_per_call() {
        // Revue : les PIDs peuvent être ÉGAUX entre conteneurs (namespaces
        // séparés, boot simultané) — le suffixe tmp doit porter un composant
        // unique supplémentaire, sinon deux writers à pid égal s'écrasent en
        // create+truncate (contenu intercalé → rename d'un fichier déchiré).
        let target = Path::new("/data/storage/.hub_credentials");
        let t1 = atomic_tmp_path(target);
        let t2 = atomic_tmp_path(target);
        // Format <cible>.tmp.<pid>.<uuid4 hex 32> — parité Python uuid4().hex.
        let name = t1.file_name().unwrap().to_str().unwrap();
        assert!(
            name.starts_with(".hub_credentials.tmp."),
            "préfixe <cible>.tmp.<pid> attendu : {name}"
        );
        let suffix = &name[".hub_credentials.tmp.".len()..];
        let mut parts = suffix.splitn(2, '.');
        let pid = parts.next().expect("pid dans le suffixe");
        assert!(!pid.is_empty() && pid.chars().all(|c| c.is_ascii_digit()));
        let unique = parts.next().expect("composant unique dans le suffixe");
        assert_eq!(unique.len(), 32, "uuid4 hex 32 (parité Python uuid4().hex)");
        assert!(unique.chars().all(|c| c.is_ascii_hexdigit()));
        // Même répertoire que la cible (rename atomique même filesystem).
        assert_eq!(t1.parent(), target.parent());
        // Unicité : pid identique dans ce process → le composant unique doit
        // suffire ; deux appels successifs ne partagent JAMAIS de tmp.
        assert_ne!(t1, t2);
        assert_ne!(atomic_tmp_path(target), atomic_tmp_path(target));
    }

    #[test]
    fn test_truncate_chars_is_char_safe() {
        assert_eq!(truncate_chars("abcdef", 3), "abc");
        assert_eq!(truncate_chars("héllo", 3), "hél");
        assert_eq!(truncate_chars("ab", 10), "ab");
    }

    // -- resync sous flock : adoption du fichier partagé sans réseau --------
    // Déplacés de tests/test_registry.rs : `recover_credentials` est
    // `pub(crate)`, un test d'intégration (hors caisse) ne peut plus l'appeler.

    use std::fs;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// Config pointant vers le serveur wiremock (hub_api_internal_url = mock).
    fn wiremock_config(server_uri: &str) -> Config {
        let rest = server_uri.strip_prefix("http://").expect("uri http://");
        let (host, port) = rest.rsplit_once(':').expect("host:port");
        let pairs = [
            ("APP_SLUG", "mon-app"),
            ("HUB_INTERNAL_HOST", host),
            ("HUB_API_PORT", port),
        ];
        Config::from_map(
            &pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        )
    }

    fn register_ok(client_id: &str, client_secret: &str, is_new: bool) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "is_new": is_new,
            "credentials": {"client_id": client_id, "client_secret": client_secret},
        }))
    }

    /// Écrit le fichier partagé `cid\nsecret\n<version courante>`.
    fn write_shared_credentials(
        dir: &Path,
        client_id: &str,
        client_secret: &str,
        cfg: &Config,
    ) -> PathBuf {
        let file = dir.join(".hub_credentials");
        fs::write(
            &file,
            format!("{client_id}\n{client_secret}\n{}", cfg.app_version()),
        )
        .expect("écrire le fichier partagé");
        file
    }

    /// Requêtes reçues par le Hub maquetté sur `route`.
    async fn received_at(server: &MockServer, route: &str) -> Vec<wiremock::Request> {
        server
            .received_requests()
            .await
            .expect("requêtes enregistrées")
            .into_iter()
            .filter(|r| r.url.path() == route)
            .collect()
    }

    #[tokio::test]
    async fn test_recover_adopts_fresher_shared_credentials() {
        // Storage partagé : nos credentials A sont chargées, puis une autre
        // instance (worker) a resync avant nous → le fichier contient B.
        // recover_credentials() doit ADOPTER B sans AUCUN appel réseau (le
        // re-register ré-émettrait un secret et invaliderait l'autre instance).
        let server = MockServer::start().await;
        // Aucune route montée : tout POST qui passerait le filet échouerait le test.
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = wiremock_config(&server.uri());
        write_shared_credentials(dir.path(), "cid-a", "sec-a", &cfg);
        let registry =
            Registry::new(Arc::new(cfg.clone())).with_storage_dir(dir.path().to_path_buf());
        registry.register().await.expect("cache-hit register (A)");

        // L'autre instance a réécrit le fichier partagé (credentials B).
        let shared = write_shared_credentials(dir.path(), "cid-b", "sec-b", &cfg);

        let creds = registry
            .recover_credentials()
            .await
            .expect("adoption du fichier partagé");
        assert_eq!(creds.client_id, "cid-b", "credentials B adoptées");
        assert_eq!(creds.client_secret, "sec-b");
        let cached = registry.credentials().expect("état mémoire");
        assert_eq!(cached.client_id, "cid-b", "mémoire mise à jour vers B");
        assert_eq!(cached.client_secret, "sec-b");

        assert!(
            server
                .received_requests()
                .await
                .expect("requêtes enregistrées")
                .is_empty(),
            "AUCUN appel réseau lors d'une adoption"
        );
        // Fichier intact (adoption sans réécriture).
        assert_eq!(
            fs::read_to_string(&shared).expect("lire fichier partagé"),
            format!("cid-b\nsec-b\n{}", cfg.app_version())
        );
    }

    #[tokio::test]
    async fn test_recover_rotates_when_file_unchanged() {
        // Fichier = mémoire = A (secret périmé partout) → chaîne actuelle :
        // re-register → credentials mises à jour depuis la réponse (non-régression).
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/auth/token"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"access_token": "tok-recover"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/apps/register"))
            .respond_with(register_ok("cid-new", "sec-new", false))
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = wiremock_config(&server.uri());
        write_shared_credentials(dir.path(), "cid-a", "sec-a", &cfg);
        let registry =
            Registry::new(Arc::new(cfg.clone())).with_storage_dir(dir.path().to_path_buf());
        registry.register().await.expect("cache-hit register (A)");

        let creds = registry
            .recover_credentials()
            .await
            .expect("rotation sur fichier inchangé");
        assert_eq!(creds.client_id, "cid-new");
        assert_eq!(creds.client_secret, "sec-new");

        let registers = received_at(&server, "/api/apps/register").await;
        assert_eq!(
            registers.len(),
            1,
            "exactement 1 POST register (chaîne actuelle)"
        );
        // Parité enforced : le re-register porte le token SA minté au passage.
        let auth = registers[0]
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok());
        assert_eq!(auth, Some("Bearer tok-recover"));
        assert_eq!(
            fs::read_to_string(dir.path().join(".hub_credentials")).expect("lire"),
            format!("cid-new\nsec-new\n{}", cfg.app_version()),
            "credentials mises à jour dans le fichier"
        );
    }

    #[test]
    fn test_recover_credentials_is_not_public() {
        // Verrou d'API : aucune voie de resync du registry n'est publique.
        // `recover_credentials` refait la ré-inscription sans la garde du
        // coupe-circuit ni le throttle de 30 s, qui vivent dans `M2M` —
        // publique, elle contournerait le coupe-circuit de l'impasse 401.
        // Toute définition d'une fonction de resync ou de récupération doit
        // donc être `pub(crate)` au plus large. Seules les définitions
        // comptent : les lignes de commentaire sont ignorées.
        let resync_definitions: Vec<&str> = include_str!("registry.rs")
            .lines()
            .map(str::trim_start)
            .filter(|line| !line.starts_with("//"))
            .filter(|line| line.starts_with("pub"))
            .filter(|line| {
                let name = line.split("fn ").nth(1).unwrap_or_default();
                name.starts_with("recover_") || name.starts_with("auto_resync")
            })
            .collect();
        assert!(
            resync_definitions
                .iter()
                .any(|line| line.contains("fn recover_credentials(")),
            "le verrou doit voir la définition de `recover_credentials` : {resync_definitions:?}"
        );
        for definition in resync_definitions {
            assert!(
                definition.starts_with("pub(crate)"),
                "voie de resync publique, attendue `pub(crate)` au plus large : {definition}"
            );
        }
    }
}
