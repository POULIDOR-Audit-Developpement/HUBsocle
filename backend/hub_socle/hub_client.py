# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""
Client Hub pour l'auto-enregistrement M2M et la communication inter-services.

Fonctionnalités :
- Auto-enregistrement au démarrage
- Régénération automatique du secret si invalide (401)
- Cache du token M2M avec renouvellement automatique
- Retry automatique en cas d'erreur d'authentification
- Thread-safety avec asyncio.Lock()
- Découverte dynamique des services partagés (IS_SHARED)
- Protection contre les enregistrements concurrents (multi-workers)
"""
import httpx
import asyncio
import os
import random
import tempfile
import time
import uuid
from contextlib import contextmanager
from contextvars import ContextVar
from enum import Enum, auto
from typing import Optional, List, Dict, Awaitable, Callable

# fcntl n'est pas disponible sur Windows — fallback sans file locking
try:
    import fcntl
    HAS_FCNTL = True
except ImportError:
    HAS_FCNTL = False
from dataclasses import dataclass
from datetime import datetime, timedelta, timezone
import logging

from hub_socle.config import get_settings, APP_VERSION
from hub_socle.logging_config import HubClock
from pathlib import Path
from hub_socle.outbox import outbox_service
import yaml

logger = logging.getLogger(__name__)


# ---------------------------------------------------------------------------
# Piggyback utilisateur (porté d'exemple-app — agent/tools/_auth)
#
# Token utilisateur courant porté par une ContextVar : chaque requête/job
# conserve son propre token sans le faire transiter par toutes les signatures
# d'appels. `call_hub_endpoint` résout : _auth_token explicite > HUB_USER_TOKEN
# > token M2M (service account). Le token n'est JAMAIS loggé.
# ---------------------------------------------------------------------------
HUB_USER_TOKEN: ContextVar[Optional[str]] = ContextVar("hub_user_token", default=None)


@contextmanager
def user_token_context(token: Optional[str]):
    """Expose `token` comme token utilisateur pendant la durée du bloc.

    Usage : `with user_token_context(token): await hub_client.call_hub_endpoint(...)`.
    set → yield → reset : le token ne fuit pas hors du bloc, même en cas
    d'exception.
    """
    reset_token = HUB_USER_TOKEN.set(token)
    try:
        yield
    finally:
        HUB_USER_TOKEN.reset(reset_token)

# Répertoire pour les credentials - /app/storage en container, fallback /tmp en local/test
def _select_storage_dir(primary: Path) -> Path:
    """Retourne `primary` si un fichier peut réellement y être créé, sinon /tmp.

    Le probe crée un fichier temporaire : mkdir(exist_ok=True) seul ne
    détecte PAS un répertoire existant mais non accessible en écriture
    (cas conteneur : /app/storage appuser, exécution des tests en root
    sans CAP_DAC_OVERRIDE effectif — l'import passait, le premier
    open() du lock lâchait PermissionError). Fallback historique : /tmp.
    Upstream app-exemple-d (0.5.3) — vague B8.
    """
    try:
        primary.mkdir(parents=True, exist_ok=True)
        with tempfile.NamedTemporaryFile(dir=primary, prefix=".storage_probe_"):
            return primary
    except OSError:
        logger.warning(f"⚠️ {primary} inaccessible en écriture, fallback vers /tmp")
        return Path("/tmp")


def _atomic_tmp_path(target: Path) -> Path:
    """Chemin tmp unique pour écriture atomique : `<cible>.tmp.<pid>.<uuid4>`.

    Le pid seul ne suffit PAS entre conteneurs (namespaces séparés : des pids
    ÉGAUX au boot simultané — précisément le scénario cible — ouvriraient le
    même tmp en create+truncate → contenu intercalé → rename d'un fichier
    déchiré) : le composant uuid4 hex 32 rend le tmp introuvable par un
    writer concurrent même à pid égal. Format PARITAIRE avec la crate Rust
    (`Uuid::new_v4().simple()`, 32 hex sans tirets).
    """
    return target.with_name(f"{target.name}.tmp.{os.getpid()}.{uuid.uuid4().hex}")


def _resolve_storage_base() -> Path:
    """Dossier storage de base : HUB_CLIENT_STORAGE_DIR si défini et non vide
    (surcharge déploiement — volume partagé multi-instances), sinon
    /app/storage (défaut conteneur inchangé). Parité `resolve_storage_base`
    de la crate Rust hub-client (unset OU vide → défaut). La probe
    d'écriture + fallback /tmp restent dans _select_storage_dir.
    """
    raw = os.environ.get("HUB_CLIENT_STORAGE_DIR")
    if raw:
        logger.info(f"📁 Storage dir depuis HUB_CLIENT_STORAGE_DIR: {raw}")
        return Path(raw)
    return Path("/app/storage")


_storage_dir = _select_storage_dir(_resolve_storage_base())

# Nombre max de tentatives de resync automatique
MAX_RESYNC_ATTEMPTS = 3

# Marqueur idempotent envoyé sur CHAQUE POST register (valeur "1") : un Hub
# récent répond alors `secret_rotated: false` sans ré-émettre le secret quand
# la preuve M2M du token SA est valide (anti-course multi-instances). Un Hub
# legacy ignore ce header et tourne le secret comme aujourd'hui (compat
# ascendante bidirectionnelle). Parité REGISTER_IDEMPOTENT_HEADER de la crate
# Rust hub-client.
_REGISTER_IDEMPOTENT_HEADER = "X-Hub-Register-Idempotent"

# Cooldown entre resyncs automatiques (401) — parité _auto_resync et constante
# RESYNC_COOLDOWN_SECONDS de la crate Rust.
_RESYNC_COOLDOWN_SECONDS = 30

# Cooldown M2M sur 403 « Service account désactivé » (incidents 09-10/11/2026
# et 03/12/2026) : dès le premier refus, on cesse TOUT appel réseau (ni mint
# ni register) pendant un délai exponentiel entre cycles applicatifs — le
# secret est valide mais inactif côté Hub (app pending / SA suspendu), le
# réinscrire ne ferait qu'obtenir 401 « Token M2M requis » et perdre le
# secret. Levé au premier mint 200.
# Plafond 300 s (et non 1800, atteint en 30 min) : une approbation différée
# (app pending toute la nuit) doit se rétablir ≤ 300 s de cooldown + une
# cadence de boucle (15 s), pas une demi-heure plus tard. Charge induite
# négligeable : 1 mint / 5 min / app en attente, très en-deçà du rate-limit
# Hub (20 mint/min par client_id). Parité M2M_403_COOLDOWN_MAX_S de la crate
# Rust hub-client.
_M2M_403_COOLDOWN_BASE_S = 60
_M2M_403_COOLDOWN_MAX_S = 300

# Coupe-circuit de l'impasse M2M (spec 2026-12-06 §6.6) : identifiants en
# mémoire, mais jeton 401 PUIS ré-inscription refusée (401 « Token M2M
# requis pour réinscrire cette application »). Avant : 2 mints + 1 register
# à chaque cycle applicatif (15 s), indéfiniment. La branche 401 en échec
# pose le cooldown M2M sur ces paliers, comptés par _m2m_401_strikes —
# distinct des strikes 403, même cooldown : un seul silence réseau pour les
# deux. Remis à zéro au premier jeton 200. Gigue ± 20 % pour que les apps
# d'une flotte ne retombent pas toutes en même temps. Parité
# M2M_401_BACKOFF_STEPS_S de la crate Rust hub-client.
_M2M_401_BACKOFF_STEPS_S: tuple[int, ...] = (15, 30, 60, 120, 300, 600, 1200, 1800)
_M2M_JITTER_RATIO: float = 0.2


def _apply_jitter(seconds: float) -> float:
    """`seconds` perturbé de ± _M2M_JITTER_RATIO (parité jitter_factor de la crate Rust)."""
    return seconds * (1 + random.uniform(-_M2M_JITTER_RATIO, _M2M_JITTER_RATIO))


class _ResyncOutcome(Enum):
    """Issue d'un resync automatique après un 401 (jeton ou appel).

    Parité ResyncOutcome de la crate Rust hub-client (réussi / ignoré /
    échec), plus fine sur la cause d'un resync TENTÉ : le message de
    l'impasse dit pourquoi la récupération s'est arrêtée. Un « Resync
    échoué » qui affirme toujours « ré-inscription refusée par le Hub »
    mentait sur un Hub injoignable, un statut inattendu ou un simple
    throttle — sans appel réseau.
    """
    RECOVERED = auto()
    #: Aucun appel réseau : cooldown M2M actif, ou moins de 30 s depuis la
    #: dernière tentative.
    IGNORED = auto()
    #: Tenté, refusé par le Hub (401).
    REFUSED = auto()
    #: Tenté, Hub injoignable ou erreur réseau.
    IMPOSSIBLE = auto()
    #: Tenté, autre statut (ou réponse incohérente).
    FAILED = auto()

    @property
    def cause(self) -> str:
        """La cause, pour le message d'impasse. Le secret n'y figure jamais."""
        return _RESYNC_CAUSES[self]


_RESYNC_CAUSES = {
    _ResyncOutcome.REFUSED: "ré-inscription refusée par le Hub : identifiants M2M orphelins",
    _ResyncOutcome.IGNORED: "ré-inscription ignorée (dernière tentative il y a moins de 30 s)",
    _ResyncOutcome.IMPOSSIBLE: "ré-inscription impossible (Hub injoignable ou erreur réseau)",
    _ResyncOutcome.FAILED: "ré-inscription en échec (statut inattendu du Hub)",
}


# Hooks d'armement du coupe-circuit de l'impasse M2M : appelés chaque fois que
# la branche 401 en échec pose un cooldown (jamais pendant le cooldown qui
# suit). La boucle de reconnexion de l'app (hub_socle.app) s'y inscrit : elle
# ne tournait qu'au démarrage et s'arrête au premier succès, or une app saine
# au boot dont le secret tourne plus tard doit garder son tick de 15 s
# (relecture du fichier partagé — spec 2026-12-06 §6.6).
_dead_end_hooks: List[Callable[[], Awaitable[None]]] = []


def register_dead_end_hook(hook: Callable[[], Awaitable[None]]) -> None:
    """Abonne `hook` (asynchrone, sans argument) à l'armement du coupe-circuit
    de l'impasse M2M. Chaque hook est appelé dans un try/except : une erreur
    ne casse ni les hooks suivants ni le client."""
    _dead_end_hooks.append(hook)


def unregister_dead_end_hook(hook: Callable[[], Awaitable[None]]) -> None:
    """Retire `hook` (no-op s'il n'est pas ou plus inscrit).

    À l'arrêt de l'app : un hook resté inscrit capturerait une app arrêtée
    et relancerait une boucle de reconnexion à chaque armement.
    """
    try:
        _dead_end_hooks.remove(hook)
    except ValueError:
        pass


# Durée de cache pour les services découverts (en secondes)
DISCOVERED_SERVICES_CACHE_TTL = 60

# Fichier de lock pour éviter les enregistrements concurrents entre workers
REGISTER_LOCK_FILE = str(_storage_dir / ".hub_register.lock")
# Fichier de credentials partagé entre workers
CREDENTIALS_FILE = str(_storage_dir / ".hub_credentials")

# 401 de réinscription (credentials M2M absents/invalidés, ex. atelier
# recyclé sur fiche fantôme) : une seule ligne ERROR, les répétitions
# passent en DEBUG (design 2026-11-28 §4 — pas de flood de logs, la
# boucle de reconnexion backoffe désormais). Reset à chaque register 200.
_register_401_logged = False
# depends.yaml : en conteneur il est copié sous /app ; sur l'hôte il est
# cherché dans le CWD (racine du dépôt app ou socle) puis via les ancres
# package (backend/hub_socle/ puis backend/, layout historique).
DEPENDS_DOCKER_FILE = Path("/app/depends.yaml")
DEPENDS_BACKEND_FILE = Path(__file__).resolve().parent / "depends.yaml"
DEPENDS_ROOT_FILE = Path(__file__).resolve().parent.parent / "depends.yaml"


def _find_depends_file() -> Optional[Path]:
    """Retourne le premier depends.yaml existant (Docker, CWD hôte, ancres), sinon None."""
    for candidate in (
        DEPENDS_DOCKER_FILE,
        Path.cwd() / "depends.yaml",
        DEPENDS_BACKEND_FILE,
        DEPENDS_ROOT_FILE,
    ):
        if candidate.is_file():
            return candidate
    return None


@dataclass
class DiscoveredService:
    """Service découvert via le Hub (en mode IS_SHARED)."""
    slug: str
    name: str
    api_url: str
    description: Optional[str] = None
    # Informations réseau
    ip: Optional[str] = None
    api_port: Optional[int] = None
    frontend_port: Optional[int] = None
    frontend_url: Optional[str] = None
    # Métadonnées
    version: Optional[str] = None
    registered_at: Optional[str] = None
    last_seen: Optional[str] = None
    # Statut détaillé
    is_healthy: bool = True
    is_shared: bool = True
    status: Optional[str] = None  # ex: "online", "offline", "degraded"


@dataclass
class HubCredentials:
    """Credentials M2M. Sauvegardés dans un fichier local (mode 0600) pour partage entre workers."""
    client_id: str
    client_secret: str
    access_token: Optional[str] = None
    token_expires_at: Optional[datetime] = None
    # Version de l'app au moment du dernier enregistrement effectif. Absente
    # dans les fichiers legacy (2 lignes) — traite comme « différente ».
    version: Optional[str] = None


class HubClient:
    """
    Client pour communiquer avec le Hub.
    Gère l'auto-enregistrement et les tokens M2M.
    
    Fonctionnalités de résilience :
    - Détection automatique des credentials invalides (401)
    - Régénération automatique du secret
    - Retry transparent pour l'appelant
    - Protection contre les régénérations concurrentes (asyncio.Lock)
    """
    
    def __init__(self):
        self.settings = get_settings()
        self._credentials: Optional[HubCredentials] = None
        self._public_key: Optional[str] = None
        self._jwks: Optional[dict] = None
        # Client HTTP partagé (connection pooling)
        self._http_client: Optional[httpx.AsyncClient] = None
        # Lock pour éviter les régénérations concurrentes
        self._resync_lock = asyncio.Lock()
        self._last_resync_attempt: Optional[datetime] = None
        self._resync_count: int = 0
        # Cache des services découverts
        self._discovered_services: Dict[str, DiscoveredService] = {}
        self._discovered_services_fetched_at: Optional[datetime] = None
        # Ré-entrance : register() est appelé en cascade via get_m2m_token
        # (401 → resync → register ; 409/404 → réenregistrement) pendant
        # que le chemin sync post-register tient déjà le lock fichier. Sans
        # ce flag, le register interne attend un flock posé par lui-même →
        # deadlock. Le 403 « SA désactivé » ne réinscrit PLUS (credentials
        # conservées + cooldown, voir get_m2m_token).
        self._register_in_progress = False
        # Dernier register répondu « inchangé » (secret_rotated: false —
        # secret conservé) : register() saute alors la poussée d'état
        # (_sync_state_to_hub), parallèle du short-circuit Rust où aucun
        # sync automatique n'existe sur ce chemin. Reset à chaque
        # _do_register (parité register idempotent de la crate Rust).
        self._last_register_unchanged = False
        # Cooldown M2M après 403 « SA désactivé » (voir _M2M_403_COOLDOWN_*) :
        # None = pas de cooldown ; sinon datetime UTC jusqu'auquel on ne
        # tente NI mint NI register (renvoie None sans appel réseau). Posé
        # aussi par la branche 401 en échec (impasse, voir
        # _M2M_401_BACKOFF_STEPS_S) : un seul cooldown pour les deux.
        self._m2m_cooldown_until: Optional[datetime] = None
        self._m2m_403_strikes: int = 0
        # Échecs consécutifs de l'impasse 401 (jeton 401, resync en échec) :
        # index du palier de cooldown. Remis à zéro au premier jeton 200.
        self._m2m_401_strikes: int = 0
        # Un seul ERROR par épisode d'impasse M2M, puis DEBUG (voir
        # _log_dead_end). Réarmé au premier jeton 200 et à l'adoption.
        self._dead_end_logged: bool = False
        # Cause d'arrêt de la récupération en cours (voie 404, refus, Hub
        # injoignable…) : posée par le site d'échec de la chaîne, lue par
        # _auto_resync_detailed à sa sortie — voir _recovery_stopped_on.
        self._last_recovery_failure: Optional[_ResyncOutcome] = None
        # Canal M2M indisponible : posé quand un mint est refusé (403 SA
        # désactivé / 401 secret invalide), levé au mint 200. Lu par la
        # santé (hub_connected) — app.state.is_registered, figé au boot,
        # ne suffit pas (faux vert sur Hub strict, app pending).
        self._m2m_unavailable: bool = False

    def _load_depends_yaml(self) -> list:
        """Lit depends.yaml (backend/ puis racine) s'il existe. Retourne [] sinon.

        Retourne la liste brute d'entrées : [{"slug": "X", "note": "..."}, ...].
        Jamais d'exception — l'app doit démarrer même si le fichier est corrompu.
        """
        depends_file = _find_depends_file()
        if depends_file is None:
            return []
        try:
            data = yaml.safe_load(depends_file.read_text()) or {}
            return data.get("depends_on", []) or []
        except Exception as e:
            logger.warning(f"⚠️ depends.yaml illisible ({depends_file}): {e}")
            return []

    async def _get_client(self) -> httpx.AsyncClient:
        """Retourne le client HTTP partagé, le créant si nécessaire."""
        if self._http_client is None or self._http_client.is_closed:
            self._http_client = httpx.AsyncClient(timeout=10.0)
        return self._http_client

    async def close(self) -> None:
        """Ferme le client HTTP partagé. À appeler au shutdown de l'application."""
        if self._http_client and not self._http_client.is_closed:
            await self._http_client.aclose()
            self._http_client = None

    async def sync_hub_time(self) -> bool:
        """Synchronise l'horloge de logging sur l'heure du Hub.

        GET /api/system/time (public, sans auth) → epoch_ms ; l'offset
        (heure hub − heure locale) est mesuré au point médian
        request/réponse pour absorber la latence réseau. Appelé après
        chaque (re)connexion Hub et périodiquement par la boucle de fond
        (HUB_TIME_SYNC_INTERVAL). En cas d'échec, le dernier offset est
        conservé (fallback : heure locale UTC, conforme règle parc n°10).
        """
        was_synced = HubClock.shared().synced
        t0 = time.time()
        try:
            client = await self._get_client()
            url = f"{self.settings.hub_api_internal_url.rstrip('/')}/api/system/time"
            response = await client.get(url, timeout=5.0)
            t1 = time.time()
            if response.status_code != 200:
                logger.warning(f"⚠️ Sync heure Hub: HTTP {response.status_code}")
                return False
            epoch_ms = response.json().get("epoch_ms")
            if not isinstance(epoch_ms, (int, float)) or epoch_ms <= 0:
                logger.warning(
                    "⚠️ Sync heure Hub: epoch_ms absent/invalide (Hub trop ancien ?)"
                )
                return False
            offset = HubClock.shared().apply_epoch_ms(int(epoch_ms), t0, t1)
            if not was_synced:
                logger.info(
                    f"⏱️ Horodatage des logs aligné sur l'heure du Hub "
                    f"(offset {offset:+.3f}s, resynchro toutes les "
                    f"{self.settings.HUB_TIME_SYNC_INTERVAL}s)"
                )
            else:
                logger.debug(f"⏱️ Heure Hub resynchronisée (offset {offset:+.3f}s)")
            return True
        except Exception as e:
            logger.warning(f"⚠️ Sync heure Hub impossible ({e}) — offset conservé")
            return False
    
    @property
    def is_registered(self) -> bool:
        """Vérifie si l'app est enregistrée auprès du Hub."""
        return self._credentials is not None

    @property
    def is_m2m_unavailable(self) -> bool:
        """True si le dernier mint M2M a été refusé (403 SA désactivé / 401
        secret invalide) — levé au mint 200. Consommé par la santé
        (`hub_connected`) pour ne pas reporter un faux vert."""
        return self._m2m_unavailable
    
    @property
    def credentials(self) -> Optional[HubCredentials]:
        """Retourne les credentials M2M."""
        return self._credentials
    
    def _save_credentials_to_file(self) -> None:
        """Sauvegarde les credentials dans un fichier partagé entre workers.

        Écriture atomique : tmp `<cible>.tmp.<pid>` dans le MÊME répertoire,
        mode 0600 posé DÈS la création, puis os.replace (remplacement POSIX
        atomique) — un lecteur concurrent (autre instance sur le volume
        partagé) ne voit jamais un fichier tronqué/moitié-écrit. Parité
        save_credentials_to_file de la crate Rust hub-client.
        """
        if self._credentials:
            tmp_path = None
            try:
                target = Path(CREDENTIALS_FILE)
                target.parent.mkdir(parents=True, exist_ok=True)
                # tmp unique `<cible>.tmp.<pid>.<uuid4>` (revue : pids égaux
                # inter-conteneurs au boot simultané).
                tmp_path = _atomic_tmp_path(target)
                # Écrire avec permissions restrictives (lecture/écriture
                # propriétaire uniquement), posées DÈS la création du tmp
                # (pas de fenêtre 0644) — parité os.open(..., 0o600) historique.
                fd = os.open(tmp_path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
                with os.fdopen(fd, 'w') as f:
                    # 3e ligne = version de l'app au moment de l'enregistrement :
                    # permet à register() de détecter une montée de version.
                    f.write(f"{self._credentials.client_id}\n{self._credentials.client_secret}\n{self._credentials.version or ''}")
                    f.flush()
                    os.fsync(f.fileno())
                # replace = remplacement atomique même filesystem (tmp dans le
                # même répertoire) ; le tmp est supprimé en cas d'échec
                # (jamais de résidu).
                os.replace(tmp_path, target)
                tmp_path = None
                logger.debug(f"💾 Credentials sauvegardés dans {CREDENTIALS_FILE} (mode 0600)")
            except Exception as e:
                if tmp_path is not None:
                    try:
                        Path(tmp_path).unlink(missing_ok=True)
                    except Exception:
                        pass
                logger.warning(f"⚠️ Impossible de sauvegarder les credentials: {e}")
    
    def _read_credentials_from_file(self) -> Optional[HubCredentials]:
        """Lit le fichier partagé SANS toucher l'état mémoire.

        Retourne des HubCredentials (access_token=None — un token minté avec
        l'ancien secret n'est pas réutilisable) ou None si absent/corrompu.
        Parité read_credentials_file de la crate Rust hub-client : utilisé par
        _load_credentials_from_file et par l'adoption du resync multi-instances.
        """
        try:
            if os.path.exists(CREDENTIALS_FILE):
                with open(CREDENTIALS_FILE, 'r') as f:
                    lines = f.read().strip().split('\n')
                    if len(lines) >= 2:
                        return HubCredentials(
                            client_id=lines[0],
                            client_secret=lines[1],
                            # Fichier legacy (2 lignes) : version inconnue → None,
                            # ce qui déclenchera un ré-enregistrement complet.
                            version=(lines[2] or None) if len(lines) >= 3 else None,
                        )
        except Exception as e:
            logger.debug(f"Pas de credentials en cache: {e}")
        return None

    def _load_credentials_from_file(self) -> bool:
        """Charge les credentials depuis le fichier partagé."""
        shared = self._read_credentials_from_file()
        if shared is not None:
            self._credentials = shared
            logger.info(f"📂 Credentials chargés depuis {CREDENTIALS_FILE}")
            return True
        return False

    def adopt_shared_credentials_if_changed(self) -> bool:
        """Relit le fichier partagé et adopte son contenu s'il a changé.

        Purement locale : aucun appel réseau, aucun verrou, JAMAIS throttlée
        (spec 2026-12-06 §6.6 — le coupe-circuit espace les appels réseau,
        jamais la relecture du fichier, qui ne coûte rien). Une réparation
        poussée par le Hub est ainsi adoptée quel que soit le palier.

        Adopte quand la mémoire est vide ou que le secret du fichier diffère
        (même critère que l'adoption de _recover_credentials) : le contenu du
        fichier remplace la mémoire (un token minté avec l'ancien secret
        n'est pas réutilisable), le cooldown M2M est levé, les strikes 401 et
        403 remis à zéro. Le flag `is_m2m_unavailable` est laissé tel quel :
        le mint suivant décide.

        Returns:
            True si adopté, False sinon (fichier absent, illisible ou inchangé)
        """
        shared = self._read_credentials_from_file()
        if shared is None:
            return False
        if (self._credentials is not None
                and shared.client_secret == self._credentials.client_secret):
            return False
        self._credentials = shared
        self._m2m_cooldown_until = None
        self._m2m_401_strikes = 0
        self._m2m_403_strikes = 0
        self._dead_end_logged = False
        self._resync_count += 1
        logger.info(
            f"🔁 Credentials adoptées depuis le fichier partagé — cooldown M2M "
            f"levé (slug: {self.settings.APP_SLUG}, resync #{self._resync_count})"
        )
        return True

    def _log_dead_end(self, message: str) -> None:
        """Journal d'une impasse M2M (jeton 401, ré-inscription refusée).

        Un seul ERROR par épisode, puis DEBUG : plus de flood (un ERROR par
        cycle, toutes les 15 s avant le coupe-circuit). Réarmé au premier
        jeton 200 et à l'adoption du fichier partagé — un nouvel épisode
        reapporte son ERROR, lisible dans les journaux. Un seul appelant :
        _conclude_failed_resync, la conclusion unique de l'épisode (le 401
        intermédiaire de _recover_credentials et l'abandon d'un appel
        restent en DEBUG).
        """
        if self._dead_end_logged:
            logger.debug(message)
            return
        self._dead_end_logged = True
        logger.error(message)

    def _arm_dead_end(self) -> float:
        """Arme le coupe-circuit de l'impasse M2M : un échec de plus, le
        cooldown partagé (401/403) repoussé au palier de ce compte — palier
        gigué de _M2M_401_BACKOFF_STEPS_S — et le canal M2M marqué
        indisponible. Renvoie le délai effectif (secondes) avant la nouvelle
        tentative, pour le journal de l'appelant. Parité arm_dead_end de la
        crate Rust hub-client (qui rend l'échéance)."""
        self._m2m_401_strikes += 1
        cooldown_s = _apply_jitter(_M2M_401_BACKOFF_STEPS_S[
            min(self._m2m_401_strikes - 1, len(_M2M_401_BACKOFF_STEPS_S) - 1)])
        self._m2m_cooldown_until = datetime.now(timezone.utc) + timedelta(seconds=cooldown_s)
        self._m2m_unavailable = True
        return cooldown_s

    def _secret_in_memory(self) -> Optional[str]:
        """Secret M2M tenu en mémoire (None : mémoire vide)."""
        creds = self._credentials
        return creds.client_secret if creds is not None else None

    def _replaced_during_resync(self, secret_before: Optional[str]) -> bool:
        """True si un AUTRE secret est en mémoire depuis `secret_before`.

        Course adoption / récupération en vol : pendant un mint ou un resync
        en cours (await réseau), le tick de la boucle ou la relecture en
        cooldown adopte un fichier corrigé. L'échec qui arrive ensuite porte
        sur des identifiants qui ne sont plus ceux en mémoire : il ne
        conclut pas l'impasse — ni armement, ni journal d'épisode. L'appel
        suivant mint avec les nouveaux identifiants (même critère que
        l'adoption : le secret).

        Une mémoire VIDÉE n'est pas une adoption : la voie 404 (app disparue
        du Hub) vide la mémoire puis tente de réinscrire ; si cette
        ré-inscription échoue, l'impasse est conclue comme les autres —
        c'est la boucle de reconnexion, relancée par les hooks, qui réinscrit.
        """
        creds = self._credentials
        if creds is None or creds.client_secret == secret_before:
            return False
        logger.debug(
            "🔁 Identifiants M2M remplacés pendant la récupération — "
            "l'échec reçu ne concerne plus ceux en mémoire : pas d'armement, "
            "le prochain appel mint avec les nouveaux identifiants")
        return True

    def _cooldown_active(self) -> bool:
        """True tant que le cooldown M2M (401/403) n'est pas échue."""
        until = self._m2m_cooldown_until
        return until is not None and datetime.now(timezone.utc) < until

    def _recovery_stopped_on(self, outcome: _ResyncOutcome) -> bool:
        """Note la cause d'arrêt de la récupération en cours et rend False —
        le booléen que restitue chaque site d'échec de la chaîne
        (_do_register, _recover_credentials, _recover_credentials_legacy).
        L'issue est lue par _auto_resync_detailed à la sortie du verrou,
        avant tout await : elle est toujours celle de SA tentative."""
        self._last_recovery_failure = outcome
        return False

    @staticmethod
    def _outcome_of(status: int) -> _ResyncOutcome:
        """Issue d'une réponse du Hub en échec : 401 = refus, autre = échec."""
        return _ResyncOutcome.REFUSED if status == 401 else _ResyncOutcome.FAILED

    async def _conclude_failed_resync(
        self, secret_before: Optional[str], outcome: _ResyncOutcome, *,
        mint_refused: bool,
    ) -> None:
        """Conclusion unique d'un resync en échec — qu'il conclue un 401 du
        mint ou d'un appel applicatif. `mint_refused` : True quand le 401
        refusé est celui du MINT, qui fait autorité sur les identifiants.

        1. Course avec une adoption (_replaced_during_resync) : rien —
           l'échec ne concerne plus les identifiants en mémoire.
        2. Resync IGNORÉ après un 401 d'appel : rien non plus. Un 401 d'appel
           ne prouve rien sur les identifiants M2M (jeton utilisateur en
           piggyback, jeton refusé par un pair), et un resync ignoré (moins
           de 30 s depuis la tentative précédente) n'en apprend rien : le
           jeton en cache a été minté depuis, ou la récupération vient de
           réussir. Armer couperait le canal M2M à tort. Le mint reste
           l'autorité ; seul un resync TENTÉ et en échec conclut sur un appel.
        3. Cooldown déjà actif : un autre appelant vient d'armer (deux
           appelants simultanés), ou un 403 l'a posé. Ni strike, ni nouvel
           ERROR, ni hook : l'ERROR de l'épisode annonce ainsi toujours le
           délai réellement armé, et le cooldown d'un 403 (jusqu'à 300 s)
           n'est plus raccourci par un palier 401.
        4. Sinon : armement (_arm_dead_end), message informatif — la cause
           et le délai armé, un seul ERROR par épisode — et hooks : la boucle
           de reconnexion de l'app repart.
        """
        if self._replaced_during_resync(secret_before):
            return
        if not mint_refused and outcome is _ResyncOutcome.IGNORED:
            logger.debug(
                "⏸️ Resync ignoré après un 401 d'appel — rien à conclure, "
                "le prochain mint décide")
            return
        if self._cooldown_active():
            logger.debug(
                f"⏸️ Coupe-circuit M2M déjà armé "
                f"(jusqu'à {self._m2m_cooldown_until.isoformat()}) — "
                f"pas de ré-armement, pas de nouvel ERROR")
            return
        cooldown_s = self._arm_dead_end()
        self._log_dead_end(
            f"❌ Resync échoué — jeton M2M refusé (401), {outcome.cause} ; "
            f"nouvelle tentative dans {cooldown_s:.0f}s")
        await self._fire_dead_end_hooks()

    async def _resync_after_401(
        self, secret_before: Optional[str], *, mint_refused: bool,
    ) -> bool:
        """Resync automatique après un 401 — jeton refusé au mint
        (`mint_refused` True), ou appel applicatif refusé (False).
        `secret_before` : le secret en mémoire avant l'appel refusé (avant
        le mint pour get_m2m_token).

        True : identifiants récupérés, l'appelant rejoue son appel. False :
        l'échec est conclu par _conclude_failed_resync (sauf course perdue
        contre une adoption) ; l'appelant abandonne — en DEBUG, l'ERROR de
        l'épisode est porté par la conclusion.
        """
        outcome = await self._auto_resync_detailed()
        if outcome is _ResyncOutcome.RECOVERED:
            return True
        await self._conclude_failed_resync(secret_before, outcome, mint_refused=mint_refused)
        return False

    async def _fire_dead_end_hooks(self) -> None:
        """Prévient les hooks enregistrés que le coupe-circuit vient de s'armer.

        Chaque hook est isolé (try/except) : un hook défaillant ne casse ni
        les suivants ni le client. Une annulation de la tâche appelante
        (CancelledError) n'est jamais avalée.
        """
        for hook in list(_dead_end_hooks):
            try:
                await hook()
            except Exception as e:
                logger.warning(
                    f"⚠️ Hook d'impasse M2M en erreur ({type(e).__name__}: {e})")

    def _load_credentials_from_env(self) -> bool:
        """Charge les credentials M2M depuis les variables d'environnement si fournies.

        Déploiements pilotés : M2M_CLIENT_ID/M2M_CLIENT_SECRET dans l'env.
        Version inconnue → le register complet (rotation M2M) s'exécutera.
        """
        settings = get_settings()
        client_id = (getattr(settings, "M2M_CLIENT_ID", None) or "").strip()
        client_secret = (getattr(settings, "M2M_CLIENT_SECRET", None) or "").strip()
        if not client_id or not client_secret:
            return False

        self._credentials = HubCredentials(
            client_id=client_id,
            client_secret=client_secret,
        )
        self._save_credentials_to_file()
        logger.info("🔑 Credentials M2M chargés depuis l'environnement")
        return True

    def _clear_cached_credentials(self) -> None:
        """Supprime les credentials locaux devenus invalides."""
        self._credentials = None
        try:
            os.remove(CREDENTIALS_FILE)
        except OSError:
            pass
    
    async def _push_deps_to_hub(self) -> None:
        """Envoie le depends.yaml au hub (best-effort, non bloquant).

        Appelé à chaque succès de register() — que l'enregistrement soit
        nouveau ou que les credentials aient déjà été en cache.

        call_hub_endpoint renvoie None sans lever quand le mint M2M est
        refusé (app pending sur Hub strict) ou sur erreur réseau : le succès
        n'est loggé que sur une réponse effective (même motif que
        _push_shared_state_to_hub). La poussée est alors rejouée par
        sync_declared_state() au premier mint 200.
        """
        deps = self._load_depends_yaml()
        if deps:
            try:
                result = await self.call_hub_endpoint(
                    "/api/apps/dependencies",
                    method="POST",
                    json={"depends_on": deps},
                )
                if result and "error" not in result:
                    logger.info(f"📦 Dépendances envoyées au hub ({len(deps)} entrées)")
                else:
                    logger.warning(f"⚠️ Envoi dépendances au hub échoué: {result}")
            except Exception as e:
                logger.warning(f"⚠️ Envoi dépendances au hub échoué: {e}")

    async def _push_shared_state_to_hub(self) -> None:
        """Pousse l'état is_shared courant au hub (PUT /api/apps/me/shared).

        Le payload d'un premier enregistrement porte déjà is_shared, mais le
        chemin « credentials en cache » court-circuite ce payload : sans cet
        appel, changer IS_SHARED dans le .env puis redémarrer ne propage
        jamais le flag au Hub (le Hub le met à jour via /me/shared).
        Best-effort : un échec ne remet pas en cause le succès du register.
        """
        try:
            result = await self.call_hub_endpoint(
                "/api/apps/me/shared",
                method="PUT",
                params={"is_shared": self.settings.IS_SHARED},
            )
            if result and "error" not in result:
                logger.info(f"🔗 État is_shared={self.settings.IS_SHARED} poussé au hub")
            else:
                logger.warning(f"⚠️ Poussée is_shared au hub échouée: {result}")
        except Exception as e:
            logger.warning(f"⚠️ Poussée is_shared au hub échouée: {e}")

    async def _sync_state_to_hub(self) -> None:
        """Synchronise l'état déclaré de l'app au hub après un register réussi.

        Appelé par register() sur chaque succès COMPLET (credentials en cache
        ou rotation) ; SKIPPÉ sur le chemin « inchangé » (register idempotent,
        secret conservé — aucun appel réseau superflu). Contenu : dépendances
        (depends.yaml) + état is_shared courant.
        """
        await self._push_deps_to_hub()
        await self._push_shared_state_to_hub()

    async def sync_declared_state(self) -> None:
        """Rejoue la poussée de l'état déclaré (depends.yaml + is_shared).

        register() pousse cet état juste après l'enregistrement
        (_sync_state_to_hub). Sur un Hub strict, une app nouvelle s'y enregistre
        en `pending` : le mint M2M est refusé (403 SA désactivé) et les deux
        poussées échouent silencieusement — rien n'est déclaré au Hub tant que
        l'app n'a pas redémarré. Appelée par hub_reconnection_loop à la
        transition refus → premier mint 200 (une seule fois). Best-effort :
        un échec ne lève pas (même contrat que _sync_state_to_hub).
        """
        await self._sync_state_to_hub()

    async def register(self) -> bool:
        """
        Auto-enregistrement auprès du Hub.
        À appeler au démarrage de l'application.

        Utilise un lock fichier pour éviter que plusieurs workers
        ne s'enregistrent simultanément.

        Après succès (nouvel enregistrement ou cache), envoie toujours
        l'état déclaré de l'app : le graphe de dépendances (depends.yaml)
        et le flag is_shared courant.

        Ré-entrance : un appel imbriqué (get_m2m_token → 401 → resync →
        register) pendant un register en cours saute le lock fichier — le
        waiter bloquerait sinon sur un flock posé par lui-même (deadlock).
        """
        # Appel ré-entrant (cascade 401/409/404 → réenregistrement) : pas de
        # lock, pas de sync d'état (le register externe la fera).
        if self._register_in_progress:
            if self._load_credentials_from_file():
                return True
            return await self._do_register()

        # Essayer de charger les credentials depuis le fichier partagé
        # (un autre worker a peut-être déjà fait l'enregistrement)
        if self._load_credentials_from_file():
            # Bug socle corrigé : des credentials présents ne signifient pas
            # « version à jour déclarée au hub ». Si la version de l'app a
            # changé depuis le dernier enregistrement effectif (montée de
            # version déployée), refaire un register complet pour que la
            # carte du hub reflète la version réellement déployée.
            if (self._credentials.version or None) != (APP_VERSION or None):
                logger.info(
                    f"🔁 Version changée depuis le dernier enregistrement "
                    f"({self._credentials.version or 'inconnue'} → {APP_VERSION}) : "
                    f"ré-enregistrement complet (rotation M2M)"
                )
                return await self._do_register()
            await self._sync_state_to_hub()
            return True

        # Fallback : credentials M2M fournis par l'environnement
        # (déploiements pilotés — version inconnue → register complet)
        if self._load_credentials_from_env():
            return await self._do_register()

        # Utiliser un lock fichier pour éviter les enregistrements concurrents
        lock_file = None
        self._register_in_progress = True
        try:
            if HAS_FCNTL:
                lock_file = open(REGISTER_LOCK_FILE, 'w')
                # Non-blocking lock - si on ne peut pas l'obtenir, un autre worker est en train de s'enregistrer
                try:
                    fcntl.flock(lock_file.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
                except (IOError, OSError):
                    # Un autre worker a le lock, attendre qu'il finisse
                    logger.info("⏳ Enregistrement en cours par un autre worker, attente...")
                    await asyncio.sleep(2)  # Attendre un peu
                    # Réessayer de charger les credentials
                    if self._load_credentials_from_file():
                        await self._sync_state_to_hub()
                        return True
                    # Sinon, attendre le lock
                    fcntl.flock(lock_file.fileno(), fcntl.LOCK_EX)
                    # Revérifier si les credentials sont disponibles
                    if self._load_credentials_from_file():
                        await self._sync_state_to_hub()
                        return True

                # On a le lock, vérifier une dernière fois si les credentials existent
                if self._load_credentials_from_file():
                    await self._sync_state_to_hub()
                    return True

            # Faire l'enregistrement
            reg_ok = await self._do_register()
            # Chemin « inchangé » (secret conservé) : pas de poussée d'état
            # (parallèle du short-circuit version-match Rust, qui ne
            # synchronise pas non plus).
            if reg_ok and not self._last_register_unchanged:
                await self._sync_state_to_hub()
            return reg_ok

        finally:
            self._register_in_progress = False
            if lock_file:
                try:
                    if HAS_FCNTL:
                        fcntl.flock(lock_file.fileno(), fcntl.LOCK_UN)
                    lock_file.close()
                except:
                    pass
    
    async def _mint_access_token(self) -> Optional[str]:
        """Mint un token M2M (client_credentials) à partir des credentials locaux.

        Appelé AVANT le POST /api/apps/register : le Hub n'accepte un token
        SA que dans ce cas pour basculer l'app en mode enforced
        (m2m_enforcement_mode: compat → enforced, audit m2m_reregistration_enforced
        au lieu de legacy_reregistration).

        Ne déclenche JAMAIS register() (aucune récursion — contrairement à
        get_m2m_token). En cas d'échec (secret invalide, Hub injoignable),
        retourne None : l'appelant retombe sur le register sans token,
        encore toléré tant que l'app est en mode compat.
        """
        if not (self._credentials and self._credentials.client_id
                and self._credentials.client_secret):
            return None
        # Token en cache encore valide (marge 2 min) → réutiliser tel quel
        now_utc = datetime.now(timezone.utc)
        if (self._credentials.access_token
                and self._credentials.token_expires_at
                and now_utc < self._credentials.token_expires_at - timedelta(minutes=2)):
            return self._credentials.access_token
        try:
            client = await self._get_client()
            response = await client.post(
                f"{self.settings.hub_api_internal_url}/api/auth/token",
                data={
                    "grant_type": "client_credentials",
                    "client_id": self._credentials.client_id,
                    "client_secret": self._credentials.client_secret,
                }
            )
            if response.status_code == 200:
                data = response.json()
                self._credentials.access_token = data["access_token"]
                if "expires_at" in data:
                    try:
                        expires_str = data["expires_at"].replace("Z", "+00:00")
                        parsed = datetime.fromisoformat(expires_str)
                        if parsed.tzinfo is None:
                            parsed = parsed.replace(tzinfo=timezone.utc)
                        self._credentials.token_expires_at = parsed
                    except (ValueError, TypeError):
                        self._credentials.token_expires_at = now_utc + timedelta(minutes=28)
                else:
                    self._credentials.token_expires_at = now_utc + timedelta(minutes=28)
                logger.info("🔑 Token M2M minté pour l'enregistrement (mode enforced)")
                return self._credentials.access_token
            logger.warning(
                f"⚠️ Mint token M2M refusé ({response.status_code}) — "
                f"register sans token (fallback legacy, toléré en mode compat)"
            )
            return None
        except httpx.RequestError as e:
            logger.warning(
                f"⚠️ Mint token M2M impossible ({type(e).__name__}) — "
                f"register sans token (fallback legacy, toléré en mode compat)"
            )
            return None

    async def _do_register(self) -> bool:
        """Effectue l'enregistrement réel auprès du Hub."""
        global _register_401_logged
        self._last_register_unchanged = False
        try:
            client = await self._get_client()
            # Construire le payload
            payload = {
                "slug": self.settings.APP_SLUG,
                "name": self.settings.APP_NAME,
                "description": self.settings.APP_DESCRIPTION,
                "api_port": self.settings.API_PORT,
                "frontend_port": self.settings.FRONTEND_PORT,
                "is_shared": self.settings.IS_SHARED,  # Service partagé M2M
                "version": APP_VERSION,  # Version de l'app (fichier VERSION), capturée par le Hub à l'enregistrement
            }
            # Envoyer le port HTTPS si HTTPS est activé
            if self.settings.HTTPS_ENABLED and self.settings.FRONTEND_HTTPS_PORT:
                payload["frontend_https_port"] = self.settings.FRONTEND_HTTPS_PORT
            # Toujours envoyer custom_host avec l'IP de l'application
            # Permet au Hub d'utiliser l'IP correcte définie dans le .env de l'app
            # (APP_HOST si défini, sinon HUB_HOST qui est l'IP du serveur Hub)
            payload["custom_host"] = self.settings.app_host
            if self.settings.is_remote_app:
                logger.info(f"🌐 Application DISTANTE : enregistrement avec custom_host={self.settings.app_host}")
            else:
                logger.info(f"📍 Application LOCALE : enregistrement avec custom_host={self.settings.app_host}")
            
            request_kwargs = {"json": payload}
            # Credentials locaux présents → minter un token SA avant le
            # register : le Hub l'exige pour passer l'app en mode enforced
            # (sans token = legacy_reregistration, toléré seulement en compat).
            if self._credentials and not self._credentials.access_token:
                await self._mint_access_token()
            # Marqueur idempotent sur CHAQUE POST register : le Hub conserve le
            # secret si le Bearer prouve l'identité du SA owner (voir
            # _REGISTER_IDEMPOTENT_HEADER). Un Hub legacy l'ignore.
            request_kwargs["headers"] = {_REGISTER_IDEMPOTENT_HEADER: "1"}
            if self._credentials and self._credentials.access_token:
                request_kwargs["headers"]["Authorization"] = (
                    f"Bearer {self._credentials.access_token}"
                )
            response = await client.post(
                f"{self.settings.hub_api_internal_url}/api/apps/register",
                **request_kwargs,
            )
            
            if response.status_code == 200:
                _register_401_logged = False  # succès : flag 401 réarmé
                data = response.json()
                # Les credentials sont dans data["credentials"] ou directement dans data
                creds = data.get("credentials", data)
                is_new = data.get("is_new", True)

                # Register idempotent (contrat Hub récent) : `secret_rotated`
                # est TOP-LEVEL dans la réponse. False = identité prouvée
                # SANS rotation → conserver les credentials mémoire telles
                # quelles — AUCUN save, AUCUN recover. Les `credentials` de la
                # réponse ne portent alors que client_id (sans secret).
                if data.get("secret_rotated") is False:
                    if (self._credentials and self._credentials.client_id
                            and self._credentials.client_secret):
                        self._last_register_unchanged = True
                        logger.info(
                            f"✅ Register idempotent — secret conservé "
                            f"(aucune rotation, slug: {self.settings.APP_SLUG})"
                        )
                        return True
                    logger.warning(
                        "⚠️ Register idempotent sans credentials locales — "
                        "chaîne de récupération"
                    )
                
                # Si l'app existait déjà, le secret n'est pas retourné - il faut le régénérer
                if not is_new and not creds.get("client_secret"):
                    logger.info(f"Application existante, régénération du secret...")
                    return await self._recover_credentials()
                
                self._credentials = HubCredentials(
                    client_id=creds["client_id"],
                    client_secret=creds["client_secret"],
                    version=APP_VERSION,
                )
                # Sauvegarder pour les autres workers
                self._save_credentials_to_file()
                logger.info(f"✅ Application '{self.settings.APP_SLUG}' {'enregistrée' if is_new else 'reconnectée'} au Hub")
                return True
            elif response.status_code == 409:
                # App déjà enregistrée, récupérer les credentials existants
                logger.info(f"Application déjà enregistrée, récupération des credentials...")
                return await self._recover_credentials()
            elif response.status_code == 401:
                # Réinscription refusée : le Hub exige le token M2M du SA
                # owner et il est absent/invalidé (ex. atelier recyclé sur
                # fiche fantôme). Une seule ligne ERROR, les répétitions en
                # DEBUG — la boucle de reconnexion backoffe désormais.
                if not _register_401_logged:
                    logger.error(
                        "❌ Réinscription refusée par le Hub (credentials "
                        "M2M absents/invalidés) — recréer l'atelier ou "
                        "réapprovisionner le SA owner")
                    _register_401_logged = True
                else:
                    logger.debug(
                        "❌ Réinscription refusée par le Hub (credentials "
                        "M2M absents/invalidés) — recréer l'atelier ou "
                        "réapprovisionner le SA owner")
                return self._recovery_stopped_on(_ResyncOutcome.REFUSED)
            else:
                logger.error(f"❌ Échec enregistrement Hub: {response.status_code} - {response.text}")
                return self._recovery_stopped_on(self._outcome_of(response.status_code))
                    
        except httpx.RequestError as e:
            logger.error(
                f"❌ Impossible de contacter le Hub via "
                f"{self.settings.hub_api_internal_url}: "
                f"{type(e).__name__}: {e!r}"
            )
            return self._recovery_stopped_on(_ResyncOutcome.IMPOSSIBLE)
    
    async def _acquire_resync_flock(self):
        """flock `storage/.hub_register.lock` pour le resync : sérialise les
        régénérations des instances partageant le volume (la 2ᵉ relit le
        fichier APRÈS la 1ʳᵉ et adopte sans réseau). Non-bloquant → attente
        2 s → bloquant (parité register()) ; sans fcntl ou en cas d'échec →
        None (continuation sans lock, parité HAS_FCNTL = False du Rust).
        Retourne None aussi quand un register est DÉJÀ en cours dans ce
        process (cascade register()→_do_register→recover) : le lock fichier
        est alors déjà détenu par l'appelant — un second flock s'auto-
        deadlockerait."""
        if not HAS_FCNTL or self._register_in_progress:
            return None
        lock_file = None
        try:
            lock_file = open(REGISTER_LOCK_FILE, 'w')
            try:
                # Essai non-bloquant : retour immédiat, pas besoin de thread.
                fcntl.flock(lock_file.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
            except (IOError, OSError):
                logger.info("⏳ Resync en cours par une autre instance, attente...")
                await asyncio.sleep(2)
                # Revue : acquisition bloquante DÉPORTÉE hors de l'event loop
                # (asyncio.to_thread) — un LOCK_EX sync gèlerait l'API pendant
                # toute la contention (> 2 s possible).
                await asyncio.to_thread(
                    fcntl.flock, lock_file.fileno(), fcntl.LOCK_EX
                )
            return lock_file
        except (IOError, OSError) as e:
            logger.warning(f"⚠️ flock resync indisponible ({e}) — continuation sans lock")
            if lock_file:
                lock_file.close()
            return None

    async def _recover_credentials(self) -> bool:
        """
        Récupère les credentials d'une app déjà enregistrée.

        Chemin de self-healing : ré-enregistrement trusted (POST /api/apps/register).
        Le Hub fait tourner le secret si le SA existe, ou le recrée s'il a
        disparu (T1). Sur un Hub legacy sans rotation (ex: hub legacy pré-H9), le
        register répond 200 sans client_secret : on retombe alors sur la voie
        self-service legacy /me/regenerate-secret (X-Slug, whitelist réseau
        Docker) via _recover_credentials_legacy().
        Utilise un lock pour éviter les régénérations concurrentes.

        Anti-course multi-instances (parité crate Rust hub-client) : sous
        _resync_lock ET après acquisition du flock fichier, RELIRE le fichier
        credentials partagé ; si le client_secret lu diffère de celui détenu
        en mémoire (une autre instance a resync avant nous), ADOPTER les
        credentials du fichier sans AUCUN appel réseau (le re-register
        ré-émettrait un secret et invaliderait l'autre instance). Sinon
        (fichier = mémoire = secret périmé) → chaîne actuelle de rotation.
        """
        async with self._resync_lock:
            logger.debug("🔐 Lock acquis pour régénération des credentials")
            lock_file = await self._acquire_resync_flock()
            try:
                # Adoption sans réseau : le fichier partagé contient des
                # credentials plus fraîches que la mémoire (autre instance a
                # resync avant nous). Mémoire vide + fichier présent → adopte
                # aussi (des credentials à essayer valent mieux qu'une
                # ré-émission).
                shared = self._read_credentials_from_file()
                if shared is not None:
                    differs = (
                        self._credentials is None
                        or shared.client_secret != self._credentials.client_secret
                    )
                    if differs:
                        logger.info(
                            f"🔁 Credentials plus récentes détectées dans le "
                            f"fichier partagé — adoption sans appel réseau "
                            f"(slug: {self.settings.APP_SLUG})"
                        )
                        self._credentials = shared
                        self._last_resync_attempt = datetime.now(timezone.utc)
                        self._resync_count += 1
                        logger.info(
                            f"✅ Credentials adoptées depuis le fichier partagé "
                            f"pour '{self.settings.APP_SLUG}' (resync #{self._resync_count})"
                        )
                        return True
                # Fichier = mémoire (ou absent) → chaîne actuelle de rotation.
                client = await self._get_client()
                payload = {
                    "slug": self.settings.APP_SLUG,
                    "name": self.settings.APP_NAME,
                    "description": self.settings.APP_DESCRIPTION,
                    "api_port": self.settings.API_PORT,
                    "frontend_port": self.settings.FRONTEND_PORT,
                    "is_shared": self.settings.IS_SHARED,
                    "version": APP_VERSION,
                    "custom_host": self.settings.app_host,
                }
                # Envoyer le port HTTPS si HTTPS est activé (parité avec _do_register :
                # le register mid-life met à jour l'app côté Hub — sans ce champ, le Hub
                # écrase frontend_https_port à None et repasse l'URL en http)
                if self.settings.HTTPS_ENABLED and self.settings.FRONTEND_HTTPS_PORT:
                    payload["frontend_https_port"] = self.settings.FRONTEND_HTTPS_PORT
                logger.info(
                    f"🔄 Appel Hub: POST /api/apps/register "
                    f"(self-healing, slug: {self.settings.APP_SLUG})"
                )
                # Parité avec _do_register : minter un token SA si possible
                # (mode enforced). Si le secret local est invalide, le mint
                # échoue silencieusement → register sans token ; le Hub
                # (mode compat) rotate alors le secret et renvoie des
                # credentials frais — le cycle suivant sera authentifié.
                await self._mint_access_token()
                # Marqueur idempotent (CHAQUE POST register) : un Hub récent
                # répond sans rotation si le Bearer prouve l'identité.
                auth_headers = {_REGISTER_IDEMPOTENT_HEADER: "1"}
                if self._credentials and self._credentials.access_token:
                    auth_headers["Authorization"] = (
                        f"Bearer {self._credentials.access_token}"
                    )
                response = await client.post(
                    f"{self.settings.hub_api_internal_url}/api/apps/register",
                    json=payload,
                    headers=auth_headers,
                )

                if response.status_code == 200:
                    data = response.json()
                    creds = data.get("credentials", data)
                    # Register idempotent (self-heal avec preuve M2M valide) :
                    # `secret_rotated` TOP-LEVEL False → le Hub n'a PAS fait
                    # tourner le secret → conserver les credentials mémoire —
                    # AUCUN save, aucun fallback regenerate-secret.
                    if data.get("secret_rotated") is False:
                        if (self._credentials and self._credentials.client_id
                                and self._credentials.client_secret):
                            self._last_register_unchanged = True
                            logger.info(
                                f"✅ Register idempotent — secret conservé "
                                f"(aucune rotation, slug: {self.settings.APP_SLUG})"
                            )
                            self._last_resync_attempt = datetime.now(timezone.utc)
                            return True
                        logger.warning(
                            "⚠️ Register idempotent sans credentials locales — "
                            "fallback regenerate-secret"
                        )
                    if not creds.get("client_secret"):
                        logger.warning(
                            "⚠️ Register 200 sans client_secret "
                            "(Hub legacy sans rotation T1) — fallback regenerate-secret"
                        )
                        return await self._recover_credentials_legacy()
                    self._credentials = HubCredentials(
                        client_id=creds["client_id"],
                        client_secret=creds["client_secret"],
                        version=APP_VERSION,
                    )
                    self._last_resync_attempt = datetime.now(timezone.utc)
                    self._resync_count += 1
                    # Sauvegarder pour les autres workers
                    self._save_credentials_to_file()
                    logger.info(
                        f"✅ Credentials récupérés via register pour "
                        f"'{self.settings.APP_SLUG}' (resync #{self._resync_count})"
                    )
                    return True
                elif response.status_code == 404:
                    logger.warning(
                        f"⚠️ Application '{self.settings.APP_SLUG}' introuvable sur le Hub, "
                        f"réinscription avec suppression du cache local"
                    )
                    self._clear_cached_credentials()
                    return await self._do_register()
                elif response.status_code == 401:
                    # Ré-inscription refusée (401 « Token M2M requis… ») :
                    # mi-chemin de l'impasse M2M, pas sa conclusion. Pas
                    # d'ERROR ici : il est porté, une seule fois par épisode,
                    # par l'appelant qui conclut l'impasse (get_m2m_token,
                    # call_discovered_service, call_hub_endpoint — voir
                    # _log_dead_end). Parité crate Rust : le 401 de
                    # recover_credentials passe en debug!.
                    logger.debug(
                        f"❌ Impossible de récupérer les credentials: "
                        f"{response.status_code} - {response.text}"
                    )
                    return self._recovery_stopped_on(_ResyncOutcome.REFUSED)
                else:
                    logger.error(
                        f"❌ Impossible de récupérer les credentials: "
                        f"{response.status_code} - {response.text}"
                    )
                    return self._recovery_stopped_on(self._outcome_of(response.status_code))
            except httpx.RequestError as e:
                logger.error(
                    f"❌ Erreur récupération credentials via "
                    f"{self.settings.hub_api_internal_url}: "
                    f"{type(e).__name__}: {e!r}"
                )
                return self._recovery_stopped_on(_ResyncOutcome.IMPOSSIBLE)
            finally:
                if lock_file:
                    try:
                        if HAS_FCNTL:
                            fcntl.flock(lock_file.fileno(), fcntl.LOCK_UN)
                        lock_file.close()
                    except Exception:
                        pass
                logger.debug("🔓 Lock libéré")

    async def _recover_credentials_legacy(self) -> bool:
        """
        Fallback Hub legacy : POST /api/apps/me/regenerate-secret.

        Les Hubs antérieurs à la rotation M2M au register (ex: hub legacy pré-H9)
        ne retournent jamais le secret au ré-enregistrement ; leur seule voie
        de recovery est regenerate-secret avec X-Slug (ou X-Client-ID),
        autorisé par whitelist IP réseau Docker — sans token M2M.
        Sur un Hub récent cette voie répond 401 : on échoue proprement
        (fenêtre H9 → rotation, sans T1, sans issue côté client).
        """
        try:
            client = await self._get_client()
            headers = {"X-Slug": self.settings.APP_SLUG}
            if self._credentials and self._credentials.client_id:
                headers["X-Client-ID"] = self._credentials.client_id
            logger.info(
                f"🔄 Appel Hub: POST /api/apps/me/regenerate-secret "
                f"(fallback legacy, slug: {self.settings.APP_SLUG})"
            )
            response = await client.post(
                f"{self.settings.hub_api_internal_url}/api/apps/me/regenerate-secret",
                headers=headers,
            )

            if response.status_code == 200:
                data = response.json()
                creds = data.get("credentials") or data
                if not creds.get("client_secret"):
                    logger.error(
                        "❌ regenerate-secret (legacy) n'a pas retourné de client_secret"
                    )
                    return self._recovery_stopped_on(_ResyncOutcome.FAILED)
                self._credentials = HubCredentials(
                    client_id=creds.get("client_id")
                    or (self._credentials.client_id if self._credentials else ""),
                    client_secret=creds["client_secret"],
                    version=APP_VERSION,
                )
                self._last_resync_attempt = datetime.now(timezone.utc)
                self._resync_count += 1
                self._save_credentials_to_file()
                logger.info(
                    f"✅ Credentials récupérés via regenerate-secret (legacy) pour "
                    f"'{self.settings.APP_SLUG}' (resync #{self._resync_count})"
                )
                return True
            else:
                logger.error(
                    f"❌ regenerate-secret (legacy) impossible: "
                    f"{response.status_code} - {response.text}"
                )
                return self._recovery_stopped_on(self._outcome_of(response.status_code))
        except httpx.RequestError as e:
            logger.error(
                f"❌ Erreur regenerate-secret (legacy) via "
                f"{self.settings.hub_api_internal_url}: "
                f"{type(e).__name__}: {e!r}"
            )
            return self._recovery_stopped_on(_ResyncOutcome.IMPOSSIBLE)
    
    async def _auto_resync_detailed(self) -> _ResyncOutcome:
        """
        Resynchronisation automatique en cas de secret invalide, avec son
        issue (_ResyncOutcome) — parité auto_resync_detailed de la crate
        Rust hub-client, plus fine sur la cause d'un resync tenté.
        Protection contre les boucles: max 1 resync toutes les 30 secondes,
        et AUCUN appel réseau tant que le cooldown M2M est actif (403 SA
        désactivé ou impasse 401 — coupe-circuit, spec 2026-12-06 §6.6).

        Les sites qui concluent un 401 par un resync passent par
        _resync_after_401, qui en tire la conclusion de l'épisode.
        """
        now_utc = datetime.now(timezone.utc)
        # Coupe-circuit M2M : aucun réseau. get_m2m_token est déjà gardé ;
        # ce garde-fou couvre les appels applicatifs (401 sur un appel de
        # service) — et toute autre voie de resync.
        if self._cooldown_active():
            logger.debug(
                f"⏸️ Resync ignoré (cooldown M2M actif jusqu'à "
                f"{self._m2m_cooldown_until.isoformat()}) — pas d'appel réseau")
            return _ResyncOutcome.IGNORED
        # Protection contre les boucles de resync
        if self._last_resync_attempt:
            elapsed = (now_utc - self._last_resync_attempt).total_seconds()
            if elapsed < _RESYNC_COOLDOWN_SECONDS:
                logger.warning(f"⚠️ Resync ignoré (dernier il y a {elapsed:.0f}s, cooldown 30s)")
                return _ResyncOutcome.IGNORED
        
        logger.warning(f"🔄 Secret invalide détecté, resynchronisation automatique...")
        
        # Invalider le token actuel
        if self._credentials:
            logger.debug(f"🗑️ Invalidation du token actuel")
            self._credentials.access_token = None
            self._credentials.token_expires_at = None
        
        self._last_recovery_failure = None
        recovered = await self._recover_credentials()
        if recovered:
            return _ResyncOutcome.RECOVERED
        # Tentative en échec : l'horodater. Sans cela le cooldown de
        # resync de 30 s ne s'appliquait jamais (il n'était posé que
        # sur les succès) — spec 2026-12-06 §6.6.
        self._last_resync_attempt = datetime.now(timezone.utc)
        return self._last_recovery_failure or _ResyncOutcome.FAILED

    async def _auto_resync(self) -> bool:
        """`_auto_resync_detailed` réduite au booléen historique.

        Returns:
            True si resync réussi, False sinon (ignoré, refusé, impossible
            ou en échec). Les sites qui concluent un 401 utilisent
            _resync_after_401 : un False brut n'arme rien.
        """
        return await self._auto_resync_detailed() is _ResyncOutcome.RECOVERED
    
    async def get_m2m_token(self, _retry_count: int = 0) -> Optional[str]:
        """
        Obtient un token M2M pour les appels inter-services.
        
        Gère automatiquement :
        - Cache du token avec renouvellement avant expiration
        - Resync automatique si secret invalide (401)
        - Retry transparent (max 3 tentatives)
        
        Args:
            _retry_count: Compteur interne de retry (ne pas utiliser)
        
        Returns:
            Token M2M ou None si erreur
        """
        if not self._credentials:
            logger.warning("⚠️ Application non enregistrée, tentative d'enregistrement...")
            if await self.register():
                return await self.get_m2m_token(_retry_count=_retry_count)
            logger.error("❌ Impossible d'enregistrer l'application")
            return None

        # Coupe-circuit M2M (403 SA désactivé ou impasse 401) : renvoyer None
        # sans AUCUN appel réseau (ni mint ni register) tant que le délai
        # n'est pas écoulé — l'app réessaiera au prochain cycle applicatif.
        # Levé au premier mint 200.
        now_utc = datetime.now(timezone.utc)
        if self._m2m_cooldown_until and now_utc < self._m2m_cooldown_until:
            # La relecture locale n'est jamais throttlée (spec 2026-12-06
            # §6.6) : une réparation poussée dans le fichier partagé est
            # adoptée tout de suite, quel que soit le palier — le mint
            # suivant décide.
            if not self.adopt_shared_credentials_if_changed():
                logger.debug(
                    f"⏸️ Cooldown M2M actif jusqu'à {self._m2m_cooldown_until.isoformat()} "
                    f"(jeton refusé) — pas de tentative")
                return None
        
        # Vérifier si le token actuel est encore valide (marge de 2 min)
        if (self._credentials.access_token and 
            self._credentials.token_expires_at and 
            datetime.now(timezone.utc) < self._credentials.token_expires_at - timedelta(minutes=2)):
            logger.debug(f"✅ Token M2M en cache valide")
            return self._credentials.access_token
        
        logger.debug(f"🔄 Obtention d'un nouveau token M2M...")
        
        # Obtenir un nouveau token
        try:
            client = await self._get_client()
            # Secret en mémoire AVANT le mint (parité crate Rust) : un 401
            # qui revient alors qu'une adoption l'a remplacé pendant le mint
            # ne conclut pas l'épisode — voir _replaced_during_resync.
            secret_before = self._secret_in_memory()
            response = await client.post(
                f"{self.settings.hub_api_internal_url}/api/auth/token",
                data={
                    "grant_type": "client_credentials",
                    "client_id": self._credentials.client_id,
                    "client_secret": self._credentials.client_secret,
                }
            )
            
            if response.status_code == 200:
                data = response.json()
                self._credentials.access_token = data["access_token"]
                # Mint réussi → rétablissement : cooldown, strikes 403 et
                # 401, flag d'indisponibilité M2M remis à zéro
                self._m2m_cooldown_until = None
                self._m2m_403_strikes = 0
                self._m2m_401_strikes = 0
                self._m2m_unavailable = False
                self._dead_end_logged = False
                
                # Parser l'expiration si fournie
                if "expires_at" in data:
                    try:
                        expires_str = data["expires_at"].replace("Z", "+00:00")
                        parsed = datetime.fromisoformat(expires_str)
                        # S'assurer que le datetime est timezone-aware (UTC)
                        if parsed.tzinfo is None:
                            parsed = parsed.replace(tzinfo=timezone.utc)
                        self._credentials.token_expires_at = parsed
                    except (ValueError, TypeError):
                        self._credentials.token_expires_at = datetime.now(timezone.utc) + timedelta(minutes=28)
                else:
                    self._credentials.token_expires_at = datetime.now(timezone.utc) + timedelta(minutes=28)
                
                logger.info(f"✅ Token M2M obtenu (expire: {self._credentials.token_expires_at})")
                return self._credentials.access_token
            
            elif response.status_code == 401:
                # Secret invalide → resync automatique. Impasse (jeton 401,
                # ré-inscription refusée, ignorée, impossible ou en échec) :
                # _resync_after_401 conclut l'épisode — le coupe-circuit
                # coupe TOUT appel réseau (mint et register) jusqu'au
                # cooldown, palier _M2M_401_BACKOFF_STEPS_S, compteur
                # distinct des strikes 403, même cooldown — avec un seul
                # ERROR informatif (cause et délai armé) et les hooks.
                if _retry_count < MAX_RESYNC_ATTEMPTS:
                    logger.warning(f"⚠️ Erreur 401 - Secret invalide (tentative {_retry_count + 1}/{MAX_RESYNC_ATTEMPTS})")
                    if await self._resync_after_401(secret_before, mint_refused=True):
                        # Backoff exponentiel avant retry (1s, 2s, 4s)
                        backoff = 2 ** _retry_count
                        logger.info(f"🔄 Retry après resync (backoff {backoff}s)...")
                        await asyncio.sleep(backoff)
                        return await self.get_m2m_token(_retry_count=_retry_count + 1)
                else:
                    self._arm_dead_end()
                    logger.error(f"❌ Max tentatives atteint ({MAX_RESYNC_ATTEMPTS}), abandon")
                    await self._fire_dead_end_hooks()
                return None
            
            elif response.status_code == 403:
                # 403 « Service account désactivé » : app pending (Hub
                # strict) ou SA suspendu. Le secret est VALIDE mais inactif
                # côté Hub — il ne tourne pas à l'approbation. On NE purge
                # PAS les credentials et on NE réinscrit PAS : sur un Hub
                # strict la réinscription répond 401 « Token M2M requis pour
                # réinscrire cette application » (jeton absent après purge)
                # → boucle infinie, et le secret est perdu définitivement
                # (deadlock post-approbation, labo 03/12/2026). On pose le
                # cooldown exponentiel dès le 1er refus (plus de série
                # register×3 + mint×4 par cycle — incident 09-10/11/2026 :
                # 2019 réinscriptions / 2h35 côté hub) ; l'app approuvée
                # entre-temps se rétablit au premier mint 200.
                self._m2m_403_strikes += 1
                cooldown_s = min(
                    _M2M_403_COOLDOWN_MAX_S,
                    _M2M_403_COOLDOWN_BASE_S * (2 ** (self._m2m_403_strikes - 1)),
                )
                self._m2m_cooldown_until = datetime.now(timezone.utc) + timedelta(seconds=cooldown_s)
                self._m2m_unavailable = True
                logger.warning(
                    f"⏸️ Mint M2M refusé : 403 Service account désactivé "
                    f"(strike #{self._m2m_403_strikes}) — app en attente "
                    f"d'approbation ou SA suspendu côté Hub ; credentials "
                    f"conservées, nouvelle tentative dans {cooldown_s}s")
                return None
            else:
                logger.error(f"❌ Échec obtention token M2M: {response.status_code} - {response.text}")
                return None
                    
        except httpx.RequestError as e:
            logger.error(
                f"❌ Erreur obtention token M2M via "
                f"{self.settings.hub_api_internal_url}: "
                f"{type(e).__name__}: {e!r}"
            )
            return None
    
    async def ensure_valid_credentials(self) -> bool:
        """
        Vérifie que les credentials sont valides en obtenant un token.
        Utile pour tester la connexion au Hub.
        
        Returns:
            True si credentials valides, False sinon
        """
        token = await self.get_m2m_token()
        return token is not None
    
    async def fetch_jwks(self) -> Optional[dict]:
        """
        Récupère la clé publique JWKS du Hub pour valider les tokens.
        Recommandé par rapport à la clé PEM.
        """
        if self._jwks:
            return self._jwks
        
        try:
            client = await self._get_client()
            response = await client.get(
                f"{self.settings.hub_api_internal_url}/api/auth/.well-known/jwks.json"
            )
            
            if response.status_code == 200:
                self._jwks = response.json()
                logger.info("✅ Clé JWKS récupérée du Hub")
                return self._jwks
            else:
                logger.error(f"❌ Échec récupération JWKS: {response.text}")
                return None
                    
        except httpx.RequestError as e:
            logger.error(
                f"❌ Erreur récupération JWKS via "
                f"{self.settings.hub_api_internal_url}: "
                f"{type(e).__name__}: {e!r}"
            )
            return None
    
    async def fetch_public_key(self) -> Optional[str]:
        """
        Récupère la clé publique PEM du Hub (alternative à JWKS).
        """
        if self._public_key:
            return self._public_key
        
        try:
            client = await self._get_client()
            response = await client.get(
                f"{self.settings.hub_api_internal_url}/api/auth/public-key"
            )
            
            if response.status_code == 200:
                data = response.json()
                self._public_key = data.get("public_key")
                logger.info("✅ Clé publique PEM récupérée du Hub")
                return self._public_key
            else:
                logger.error(f"❌ Échec récupération clé publique: {response.text}")
                return None
                    
        except httpx.RequestError as e:
            logger.error(
                f"❌ Erreur récupération clé publique via "
                f"{self.settings.hub_api_internal_url}: "
                f"{type(e).__name__}: {e!r}"
            )
            return None

    async def discover_services(self, force_refresh: bool = False) -> Dict[str, DiscoveredService]:
        """
        Découvre les services partagés (IS_SHARED=true) disponibles via le Hub.
        
        Appelle GET /api/apps/discover qui retourne tous les services partagés
        avec leur api_url dynamique.
        
        Args:
            force_refresh: Force le rafraîchissement du cache
        
        Returns:
            Dictionnaire {slug: DiscoveredService}
        """
        # Vérifier le cache
        if not force_refresh and self._discovered_services_fetched_at:
            elapsed = (datetime.now(timezone.utc) - self._discovered_services_fetched_at).total_seconds()
            if elapsed < DISCOVERED_SERVICES_CACHE_TTL:
                logger.debug(f"✅ Services découverts en cache ({len(self._discovered_services)} services)")
                return self._discovered_services
        
        logger.info(f"🔍 Découverte des services partagés via le Hub...")
        
        # Obtenir le token M2M pour l'authentification
        token = await self.get_m2m_token()
        if not token:
            logger.error(f"❌ Impossible d'obtenir un token M2M pour la découverte des services")
            return self._discovered_services
        
        try:
            client = await self._get_client()
            response = await client.get(
                f"{self.settings.hub_api_internal_url}/api/apps/discover",
                headers={
                    "Authorization": f"Bearer {token}",
                    "X-Slug": self.settings.APP_SLUG
                }
            )
            
            if response.status_code == 200:
                data = response.json()
                # Le Hub retourne "shared_services" (priorité), "services" ou "apps"
                services = data if isinstance(data, list) else data.get("shared_services", data.get("services", data.get("apps", [])))
                
                self._discovered_services = {}
                for svc in services:
                    slug = svc.get("slug")
                    if slug:
                        self._discovered_services[slug] = DiscoveredService(
                            slug=slug,
                            name=svc.get("name", slug),
                            api_url=svc.get("api_url", ""),
                            description=svc.get("description"),
                            # Informations réseau
                            ip=svc.get("ip"),
                            api_port=svc.get("api_port"),
                            frontend_port=svc.get("frontend_port"),
                            frontend_url=svc.get("frontend_url"),
                            # Métadonnées
                            version=svc.get("version"),
                            registered_at=svc.get("registered_at"),
                            last_seen=svc.get("last_seen"),
                            # Statut détaillé
                            is_healthy=svc.get("is_healthy", True),
                            is_shared=svc.get("is_shared", True),
                            status=svc.get("status", "online" if svc.get("is_healthy", True) else "offline")
                        )
                
                self._discovered_services_fetched_at = datetime.now(timezone.utc)
                logger.info(f"✅ {len(self._discovered_services)} service(s) partagé(s) découvert(s)")
                for slug, svc in self._discovered_services.items():
                    logger.debug(f"   - {slug}: {svc.api_url} (v{svc.version or '?'}, {svc.status})")
                
                return self._discovered_services
            else:
                logger.error(f"❌ Échec découverte services: {response.status_code} - {response.text}")
                return self._discovered_services
                    
        except httpx.RequestError as e:
            logger.error(f"❌ Erreur découverte services: {e}")
            return self._discovered_services
    
    async def get_service_by_slug(self, slug: str, force_refresh: bool = False) -> Optional[DiscoveredService]:
        """
        Récupère un service découvert par son slug.
        
        Args:
            slug: Identifiant unique du service
            force_refresh: Force le rafraîchissement du cache
        
        Returns:
            DiscoveredService ou None si non trouvé
        """
        services = await self.discover_services(force_refresh=force_refresh)
        return services.get(slug)
    
    async def resolve_service_slug(self, base_slug: str, force_refresh: bool = False) -> Optional[str]:
        """
        Résout le slug réel d'un service depuis un slug de base.

        Les environnements suffixent les slugs (ex: "mon-api" → "mon-api-lab"
        en lab). Règles :
        1. correspondance exacte → base_slug
        2. sinon candidats préfixés "{base_slug}-" : on préfère celui dont le
           suffixe correspond à l'environnement de l'app (suffixe de APP_SLUG),
           sinon le plus court.
        3. aucune correspondance → None

        Le résultat est mis en cache (cohérent avec le cache discovery 60s).
        """
        cache = getattr(self, "_slug_resolution_cache", None)
        if cache is None:
            cache = self._slug_resolution_cache = {}

        if not force_refresh and base_slug in cache:
            return cache[base_slug]

        services = await self.discover_services(force_refresh=force_refresh)

        resolved: Optional[str] = None
        if base_slug in services:
            resolved = base_slug
        else:
            candidates = [s for s in services if s.startswith(f"{base_slug}-")]
            if candidates:
                own_suffix = ""
                app_slug = get_settings().APP_SLUG or ""
                if "-" in app_slug:
                    own_suffix = app_slug.rsplit("-", 1)[-1]
                for candidate in candidates:
                    if own_suffix and candidate.rsplit("-", 1)[-1] == own_suffix:
                        resolved = candidate
                        break
                if resolved is None:
                    resolved = sorted(candidates, key=len)[0]

        cache[base_slug] = resolved
        if resolved and resolved != base_slug:
            logger.info(f"🔁 Slug '{base_slug}' résolu vers '{resolved}' (environnement suffixé)")
        return resolved

    async def call_discovered_service(
        self,
        service_slug: str,
        endpoint: str,
        method: str = "GET",
        _retry_on_401: bool = True,
        _retry_on_discover: bool = True,
        *,
        timeout: float = 30.0,
        response_format: str = "json",
        **kwargs
    ):
        """
        Appelle un service découvert dynamiquement via M2M.
        
        Utilise l'api_url récupérée via discover et ajoute le header X-Slug
        pour l'identification du service cible.
        
        Args:
            service_slug: Slug du service cible (ex: "mon-autre-app")
            endpoint: Endpoint à appeler (ex: "/api/users")
            method: Méthode HTTP (GET, POST, PUT, DELETE, etc.)
            _retry_on_401: Réessayer automatiquement si 401 (défaut: True)
            _retry_on_discover: Re-découvrir si service non trouvé (défaut: True)
            timeout: Timeout httpx en secondes (défaut: 30.0)
            response_format: Format de retour — "json" (défaut, retour dict),
                "bytes" (retour bytes bruts) ou "stream" (retour l'objet
                httpx.Response avec corps déjà chargé en mémoire par le
                transport — pour les très gros fichiers, utiliser
                hub_transfert.download_file qui streame réellement ; à fermer
                par l'appelant). La garantie outbox (enqueue 5xx /
                RequestError) est active UNIQUEMENT en mode "json" ; en mode
                "bytes"/"stream" une erreur renvoie None sans outbox.
            **kwargs: Arguments supplémentaires pour httpx (json, data, params, etc.)
        
        Returns:
            dict (json), bytes (binaire) ou httpx.Response (stream) ; None si erreur
        
        Warning:
            En mode "stream", la réponse ne pouvant pas être re-jouée de façon
            fiable après resync, privilégier `_retry_on_401=False` si le flux
            est volumineux (sinon le flux est relu depuis le début au retry).
        
        Example:
            # Appeler GET /api/items sur le service "inventaire"
            result = await hub_client.call_discovered_service(
                "inventaire",
                "/api/items",
                method="GET"
            )
            
            # Appeler POST /api/orders sur le service "commandes"
            result = await hub_client.call_discovered_service(
                "commandes",
                "/api/orders",
                method="POST",
                json={"product_id": 123, "quantity": 2}
            )
        """
        if response_format not in ("json", "bytes", "stream"):
            raise ValueError(
                f"response_format invalide: {response_format!r} (attendu: json|bytes|stream)")
        # Récupérer le service découvert
        service = await self.get_service_by_slug(service_slug)

        if not service:
            if _retry_on_discover:
                logger.warning(f"⚠️ Service '{service_slug}' non trouvé, rafraîchissement du cache...")
                service = await self.get_service_by_slug(service_slug, force_refresh=True)
            
            if not service:
                logger.error(f"❌ Service '{service_slug}' non trouvé parmi les services partagés")
                return None
        
        if not service.api_url:
            logger.error(f"❌ Pas d'api_url pour le service '{service_slug}'")
            return None
        
        # Obtenir le token M2M
        token = await self.get_m2m_token()
        if not token:
            logger.error(f"❌ Impossible d'obtenir un token M2M pour appeler {service_slug}")
            return None
        
        # Construire l'URL complète
        url = f"{service.api_url.rstrip('/')}{endpoint}"
        logger.debug(f"📡 Appel service découvert: {method} {url} (X-Slug: {service_slug})")
        
        try:
            client = await self._get_client()
            headers = kwargs.pop("headers", {})
            headers["Authorization"] = f"Bearer {token}"
            headers["X-Slug"] = service_slug  # Identification du service cible
            
            response = await client.request(
                method,
                url,
                headers=headers,
                timeout=timeout,
                **kwargs
            )
            
            if response.status_code == 200:
                logger.debug(f"✅ Réponse OK de {service_slug}")
                if response_format == "bytes":
                    return response.content
                if response_format == "stream":
                    return response
                return response.json()
            
            elif response.status_code == 401 and _retry_on_401:
                # Token rejeté → resync et retry
                # Resync gardé, et conclusion unique de son échec :
                # armement, ERROR informatif, hooks (comme au mint).
                logger.warning(f"⚠️ 401 sur {method} {url}, tentative de resync...")
                if await self._resync_after_401(self._secret_in_memory(), mint_refused=False):
                    logger.info(f"🔄 Retry après resync...")
                    return await self.call_discovered_service(
                        service_slug, endpoint, method,
                        _retry_on_401=False,
                        _retry_on_discover=False,
                        timeout=timeout,
                        response_format=response_format,
                        **kwargs
                    )
                # Contexte de l'appel, pas l'ERROR de l'épisode.
                logger.debug("❌ Resync échoué, abandon de l'appel")
                return None
            
            elif response.status_code == 404 and _retry_on_discover:
                # Service peut avoir changé d'URL → re-découvrir
                logger.warning(f"⚠️ 404 sur {url}, le service a peut-être changé d'URL...")
                return await self.call_discovered_service(
                    service_slug, endpoint, method,
                    _retry_on_401=_retry_on_401,
                    _retry_on_discover=False,
                    timeout=timeout,
                    response_format=response_format,
                    **kwargs
                )
            else:
                logger.error(f"❌ Erreur appel service {service_slug}: {response.status_code} - {response.text[:200]}")
                if response.status_code >= 500:
                    if response_format != "json":
                        logger.error(f"❌ Erreur binaire service {service_slug}: {response.status_code} — pas d'outbox (JSON-only)")
                        return None
                    if method.upper() == "GET":
                        # Incident 09/11/2026 (422 m2m/sync en boucle) : les GET
                        # ne partent pas en outbox — le replay ne transporte pas
                        # les query params (un GET en file est rejoué incomplet)
                        # et une lecture perdue est refaite au prochain cycle
                        # applicatif. La garantie outbox ne couvre que les écritures.
                        logger.warning(
                            f"⚠️ GET {endpoint} en échec {response.status_code} sur "
                            f"{service_slug} — pas d'outbox (lecture : l'appelant refetchera)")
                        return None
                    try:
                        msg_id = await outbox_service.enqueue(
                            target_url=url,
                            method=method,
                            headers=kwargs.get("headers", {}),
                            payload=kwargs.get("json"),
                            target_slug=service_slug,
                            auth_context={"type": "m2m", "slug": service_slug},
                        )
                        logger.info(f"📦 Message outbox #{msg_id} créé (HTTP {response.status_code})")
                    except Exception as outbox_err:
                        logger.error(f"❌ Outbox enqueue failed: {outbox_err}")
                return None
                    
        except httpx.RequestError as e:
            logger.error(f"❌ Erreur appel service {service_slug}: {e}")
            if response_format != "json":
                logger.error(f"❌ Erreur binaire service {service_slug}: requête échouée — pas d'outbox (JSON-only)")
                return None
            if method.upper() == "GET":
                logger.warning(
                    f"⚠️ GET {endpoint} sur {service_slug} en erreur réseau ({type(e).__name__}) "
                    f"— pas d'outbox (lecture : l'appelant refetchera)")
                return None
            try:
                msg_id = await outbox_service.enqueue(
                    target_url=url,
                    method=method,
                    headers=kwargs.get("headers", {}),
                    payload=kwargs.get("json"),
                    target_slug=service_slug,
                    auth_context={"type": "m2m", "slug": service_slug},
                )
                logger.info(f"📦 Message outbox #{msg_id} créé pour {service_slug}{endpoint}")
            except Exception as outbox_err:
                logger.error(f"❌ Outbox enqueue failed: {outbox_err}")
            return None
    
    async def list_discovered_services(self, force_refresh: bool = False) -> List[DiscoveredService]:
        """
        Liste tous les services partagés disponibles.
        
        Args:
            force_refresh: Force le rafraîchissement du cache
        
        Returns:
            Liste des services découverts
        """
        services = await self.discover_services(force_refresh=force_refresh)
        return list(services.values())

    async def send_user_message(
        self,
        target_usernames: list[str],
        title: str,
        body: Optional[str] = None,
        priority: str = "info",
        action_url: Optional[str] = None,
        action_label: Optional[str] = None,
        expires_at: Optional[str] = None,
        is_resend: bool = False,
        original_hub_message_id: Optional[int] = None
    ) -> Optional[dict]:
        """
        Envoie un message à des utilisateurs via le Hub (M2M).
        
        Args:
            target_usernames: Liste des usernames destinataires
            title: Titre du message (max 200 caractères)
            body: Corps du message (optionnel)
            priority: Niveau de priorité ("info", "warning", "urgent")
            action_url: URL d'action optionnelle (lien cliquable)
            action_label: Libellé du bouton d'action (optionnel)
            expires_at: Date d'expiration ISO (optionnel)
            is_resend: Marquer comme renvoi (le Hub préfixe le titre avec [Renvoi])
            original_hub_message_id: ID du message original côté Hub (traçabilité)
        
        Returns:
            Réponse JSON du Hub ou None si erreur
        """
        payload = {
            "title": title,
            "target_usernames": target_usernames,
            "priority": priority,
        }
        if body:
            payload["body"] = body
        if action_url:
            payload["action_url"] = action_url
        if action_label:
            payload["action_label"] = action_label
        if expires_at:
            payload["expires_at"] = expires_at
        if is_resend:
            payload["is_resend"] = True
        if original_hub_message_id is not None:
            payload["original_hub_message_id"] = original_hub_message_id

        result = await self.call_hub_endpoint(
            "/api/messages/m2m/send",
            method="POST",
            json=payload
        )
        if result and "error" not in result:
            logger.info(f"📩 Message envoyé à {len(target_usernames)} utilisateur(s): {title}")
        else:
            logger.error(f"❌ Erreur envoi message: {result}")
        return result

    async def send_message(self, payload: dict) -> Optional[dict]:
        """
        Envoie un message via le Hub M2M avec un payload brut.
        
        Raccourci pour call_hub_endpoint("/api/messages/m2m/send", ...).
        Utile quand le payload est déjà construit (ex: renvoi avec champs custom).
        
        Args:
            payload: Dict contenant au minimum title et target_usernames
        
        Returns:
            Réponse JSON du Hub ou None si erreur
        """
        return await self.call_hub_endpoint(
            "/api/messages/m2m/send",
            method="POST",
            json=payload
        )

    async def call_hub_endpoint(
        self,
        endpoint: str,
        method: str = "GET",
        _retry_on_401: bool = True,
        timeout: float = 30.0,
        _auth_token: Optional[str] = None,
        **kwargs
    ) -> Optional[dict]:
        """
        Appelle directement un endpoint de l'API Hub avec authentification M2M.
        
        Contrairement à call_discovered_service qui route via un slug de service,
        cette méthode appelle directement le Hub lui-même.
        
        Args:
            endpoint: Endpoint à appeler (ex: "/api/apps/mon-app/backup")
            method: Méthode HTTP (GET, POST, PUT, DELETE)
            _retry_on_401: Réessayer automatiquement si 401 (défaut: True)
            timeout: Timeout en secondes (défaut: 30)
            _auth_token: Token explicite (piggyback, identité utilisateur).
                S'il est fourni, il remplace tout le reste (get_m2m_token() n'est
                PAS appelé). Sinon la ContextVar HUB_USER_TOKEN est consultée
                (cf. user_token_context), puis repli M2M. Paramètre nommé dédié
                car un header Authorization passé dans **kwargs serait écrasé
                par la construction des headers. Le token n'est jamais loggé.
            **kwargs: Arguments supplémentaires pour httpx (json, data, files, params, etc.)
        
        Returns:
            Réponse JSON ou None si erreur
        """
        # Résolution du token : explicite > ContextVar (piggyback utilisateur,
        # cf. user_token_context) > M2M.
        if _auth_token:
            token = _auth_token
        else:
            piggyback = HUB_USER_TOKEN.get()
            if piggyback:
                token = piggyback
            else:
                token = await self.get_m2m_token()
                if not token:
                    logger.error(f"❌ Impossible d'obtenir un token M2M pour appeler le Hub")
                    return None
        
        url = f"{self.settings.hub_api_internal_url.rstrip('/')}{endpoint}"
        logger.debug(f"📡 Appel Hub: {method} {url}")
        
        try:
            client = await self._get_client()
            headers = kwargs.pop("headers", {})
            headers["Authorization"] = f"Bearer {token}"
            headers["X-Slug"] = self.settings.APP_SLUG
            
            response = await client.request(
                method,
                url,
                headers=headers,
                timeout=timeout,
                **kwargs
            )
            
            if response.status_code == 200:
                # Essayer de parser en JSON, sinon retourner le contenu brut
                try:
                    return response.json()
                except Exception:
                    return {"success": True, "content": response.text[:500]}
            
            elif response.status_code == 401 and _retry_on_401:
                # Resync gardé, et conclusion unique de son échec :
                # armement, ERROR informatif, hooks (comme au mint).
                logger.warning(f"⚠️ 401 sur {method} {url}, tentative de resync...")
                if await self._resync_after_401(self._secret_in_memory(), mint_refused=False):
                    return await self.call_hub_endpoint(
                        endpoint, method,
                        _retry_on_401=False,
                        timeout=timeout,
                        **kwargs
                    )
                # Contexte de l'appel, pas l'ERROR de l'épisode.
                logger.debug("❌ Resync échoué, abandon de l'appel Hub")
                return None
            
            else:
                error_text = response.text[:200] if response.text else "(pas de contenu)"
                logger.error(f"❌ Erreur appel Hub: {response.status_code} - {error_text}")
                if response.status_code >= 500:
                    if method.upper() == "GET":
                        # Incident 09/11/2026 (422 m2m/sync en boucle) : les GET
                        # ne partent pas en outbox — le replay ne transporte pas
                        # les query params (un GET en file est rejoué incomplet)
                        # et une lecture perdue est refaite au prochain cycle
                        # applicatif. La garantie outbox ne couvre que les écritures.
                        logger.warning(
                            f"⚠️ GET {endpoint} en échec {response.status_code} sur le Hub "
                            f"— pas d'outbox (lecture : l'appelant refetchera)")
                        return {"error": error_text, "status_code": response.status_code}
                    try:
                        msg_id = await outbox_service.enqueue(
                            target_url=url,
                            method=method,
                            headers=kwargs.get("headers", {}),
                            payload=kwargs.get("json"),
                            target_slug="hub",
                            auth_context={"type": "m2m", "slug": "hub"},
                        )
                        logger.info(f"📦 Message outbox #{msg_id} créé (HTTP {response.status_code})")
                    except Exception as outbox_err:
                        logger.error(f"❌ Outbox enqueue failed: {outbox_err}")
                return {"error": error_text, "status_code": response.status_code}
                    
        except httpx.RequestError as e:
            logger.error(f"❌ Erreur réseau appel Hub: {e}")
            if method.upper() == "GET":
                logger.warning(
                    f"⚠️ GET {endpoint} sur le Hub en erreur réseau ({type(e).__name__}) "
                    f"— pas d'outbox (lecture : l'appelant refetchera)")
                return None
            try:
                msg_id = await outbox_service.enqueue(
                    target_url=url,
                    method=method,
                    headers=kwargs.get("headers", {}),
                    payload=kwargs.get("json"),
                    target_slug="hub",
                    auth_context={"type": "m2m", "slug": "hub"},
                )
                logger.info(f"📦 Message outbox #{msg_id} créé pour Hub{endpoint}")
            except Exception as outbox_err:
                logger.error(f"❌ Outbox enqueue failed: {outbox_err}")
            return None

    async def call_discovered_service_with_guarantee(
        self,
        service_slug: str,
        endpoint: str,
        method: str = "POST",
        payload: Optional[dict] = None,
        max_retries: int = 10,
    ) -> Optional[int]:
        """
        Appelle un service avec garantie de livraison via outbox.

        Contrairement à call_discovered_service, cette méthode écrit directement
        dans l'outbox pour une livraison asynchrone garantie.

        Returns:
            ID du message outbox, ou None si erreur avant enqueue
        """
        service = await self.get_service_by_slug(service_slug)
        if not service:
            service = await self.get_service_by_slug(service_slug, force_refresh=True)
        if not service or not service.api_url:
            logger.error(f"❌ Cannot enqueue: service '{service_slug}' not found")
            return None

        token = await self.get_m2m_token()
        if not token:
            logger.error(f"❌ Cannot enqueue: no M2M token for {service_slug}")
            return None

        url = f"{service.api_url.rstrip('/')}{endpoint}"
        headers = {"X-Slug": service_slug}
        auth_context = {"type": "m2m", "slug": service_slug}

        return await outbox_service.enqueue(
            target_url=url,
            method=method,
            headers=headers,
            payload=payload,
            target_slug=service_slug,
            auth_context=auth_context,
            max_retries=max_retries,
        )

    async def call_hub_endpoint_with_guarantee(
        self,
        endpoint: str,
        method: str = "POST",
        payload: Optional[dict] = None,
        max_retries: int = 10,
    ) -> Optional[int]:
        """
        Appelle un endpoint Hub avec garantie de livraison via outbox.

        Returns:
            ID du message outbox, ou None si erreur avant enqueue
        """
        token = await self.get_m2m_token()
        if not token:
            logger.error(f"❌ Cannot enqueue hub endpoint: no M2M token")
            return None

        url = f"{self.settings.hub_api_internal_url.rstrip('/')}{endpoint}"
        headers = {"X-Slug": self.settings.APP_SLUG}
        auth_context = {"type": "m2m", "slug": "hub"}

        return await outbox_service.enqueue(
            target_url=url,
            method=method,
            headers=headers,
            payload=payload,
            target_slug="hub",
            auth_context=auth_context,
            max_retries=max_retries,
        )

    async def fetch_app_cert(self) -> Optional[dict]:
        """
        Récupère le certificat HTTPS émis par la PKI du HUB pour cette app.

        Appelle POST /api/apps/cert/issue (Bearer token M2M + X-Slug) et
        retourne le dict {cert, key, ca, san, fingerprint} (PEM str), ou None
        si le HUB est injoignable / n'a pas émis de certificat.
        """
        data = await self.call_hub_endpoint("/api/apps/cert/issue", method="POST")
        if data and "error" not in data and data.get("cert"):
            return data
        return None

    async def report_sync(self, target_slug: str) -> None:
        """Signale au hub qu'une synchro M2M vient de réussir avec ``target_slug``.

        Met à jour ``last_sync_at`` côté hub. Best-effort : ne lève jamais,
        ne casse jamais le flux métier appelant. À appeler après un
        ``call_discovered_service`` réussi.
        """
        try:
            await self.call_hub_endpoint(
                "/api/apps/sync-report",
                method="POST",
                json={"target": target_slug},
            )
            logger.debug(f"📡 report_sync → {target_slug} ok")
        except Exception as e:
            logger.warning(f"⚠️ report_sync vers {target_slug} échoué: {e}")


# Instance singleton
hub_client = HubClient()
