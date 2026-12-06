# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""Factory create_app — cœur du socle."""
from contextlib import asynccontextmanager
from datetime import datetime, timezone
from typing import Any, Awaitable, Callable, Optional, Sequence

from fastapi import APIRouter, FastAPI
from fastapi.middleware.cors import CORSMiddleware
from pydantic.fields import FieldInfo

from hub_socle.config import Settings, get_settings, APP_VERSION
from hub_socle.database import Base, apply_migrations, close_db, init_db
from hub_socle.auth import hub_auth
from hub_socle.hub_client import hub_client, register_dead_end_hook, unregister_dead_end_hook
from hub_socle.outbox import outbox_service
from hub_socle.cert_sync import cert_sync_loop
from hub_socle.routes import core as core_routes
from hub_socle.routes.docs import router as docs_router
from hub_socle.routes.backup import router as backup_router
from hub_socle.routes.hub_data import router as hub_data_router
from hub_socle.routes.tests import router as tests_router
from hub_socle.routes.items import router as items_router
from hub_socle.routes.preferences import router as preferences_router
from hub_socle.routes.m2m import router as m2m_router
from hub_socle.routes.test_data import router as test_data_router

from hub_socle.__version import __version__ as SOCLE_VERSION

import asyncio
import logging
import os

logger = logging.getLogger(__name__)


def register_settings_extra(settings_extra: dict[str, tuple[type, Any]]) -> None:
    """Enregistre des champs Settings dynamiques AVANT tout get_settings().

    À appeler par l'app AVANT d'importer ses modules métier qui capturent
    `settings = get_settings()` au niveau module (sinon l'instance capturée
    n'aura pas les champs — AttributeError à l'exécution). Ré-entrant :
    create_app(settings_extra=...) ré-appelle cette fonction (idempotent).
    """
    if not settings_extra:
        return
    for name, (type_, default) in settings_extra.items():
        Settings.model_fields[name] = FieldInfo(default=default, annotation=type_)
    Settings.model_rebuild(force=True)
    get_settings.cache_clear()


def _apply_settings_overrides(settings_overrides: Optional[dict]) -> None:
    for key, value in (settings_overrides or {}).items():
        os.environ.setdefault(key, str(value))


async def hub_time_sync_loop():
    """Resynchronise périodiquement l'horloge de logging sur l'heure du Hub.

    No-op tant que l'app n'est pas enregistrée ; en cas d'échec, le
    dernier offset reste appliqué (fallback heure locale UTC au boot).
    """
    from hub_socle.config import get_settings as _gs
    interval = max(30, _gs().HUB_TIME_SYNC_INTERVAL)
    while True:
        try:
            await asyncio.sleep(interval)
            if hub_client.is_registered:
                await hub_client.sync_hub_time()
        except asyncio.CancelledError:
            logger.debug("🛑 Arrêt de la boucle de synchro heure Hub")
            break
        except Exception as e:
            logger.debug(f"Erreur boucle synchro heure Hub: {e}")


# Backoff de reconnexion Hub : délais entre tentatives, plafonnés au
# dernier palier (design 2026-11-28 §4 — plus de martèlement fixe 15 s,
# cf. incident atelier zombie : 3 270 401 register en quelques heures).
_BACKOFF_STEPS = (15, 30, 60, 120, 300)


async def hub_reconnection_loop():
    """Reconnexion auto au Hub, avec backoff plafonné.

    Le compteur d'échecs repart de zéro dès que `is_registered` redevient
    vrai (reset à 15 s) — la sortie en succès de la boucle repart donc
    toujours du palier minimal.

    Une fois enregistrée, l'app re-sonde le canal M2M à chaque tour, sans
    condition IS_SHARED : app `pending` sur Hub strict (mint 403, credentials
    conservées — voir HubClient.get_m2m_token), la boucle re-mint après
    l'approbation admin jusqu'au premier 200. Le cooldown M2M posé par le
    client borne les appels réseau réels. Parité M2M::wait_until_ready de la
    crate Rust hub-client.

    Au premier mint 200 qui suit un refus, l'état déclaré (depends.yaml +
    is_shared) est repoussé UNE fois (HubClient.sync_declared_state) : il n'a
    pas pu partir au register, la poussée M2M étant alors refusée. Sans
    cela, rien n'est déclaré au Hub avant un redémarrage de l'app.

    Chaque tour commence par une relecture LOCALE du fichier d'identifiants
    partagé (HubClient.adopt_shared_credentials_if_changed) : jamais
    throttlée, aucun appel réseau. Une réparation poussée par le Hub est
    ainsi adoptée en 15 s, quel que soit le palier du coupe-circuit (spec
    2026-12-06 §6.6). L'espacement des appels réseau, lui, est porté par le
    coupe-circuit du client.

    Cette relecture ne court-circuite pas register() : la ré-inscription se
    décide sur l'état d'enregistrement d'AVANT le tick, comme sans lui.
    """
    attempt = 0  # échecs consécutifs depuis le dernier enregistrement réussi
    m2m_refused = False  # True quand un mint a été refusé depuis le dernier mint 200
    while True:
        try:
            await asyncio.sleep(
                _BACKOFF_STEPS[min(attempt, len(_BACKOFF_STEPS) - 1)])
            # Décision de ré-inscription prise sur l'état AVANT le tick : si
            # l'adoption comble une mémoire vide, register() doit quand même
            # passer — c'est lui qui pousse l'état déclaré (depends.yaml,
            # is_shared) et réinscrit sur changement de version.
            was_registered = hub_client.is_registered
            # Tick local : relire le fichier partagé avant de décider d'un
            # appel réseau (lecture seule, jamais throttlée).
            hub_client.adopt_shared_credentials_if_changed()
            if not was_registered:
                logger.info("🔄 Hub non enregistré, tentative de reconnexion...")
                if await hub_client.register():
                    await hub_auth.initialize()
            m2m_ok = True
            if hub_client.is_registered:
                token = await hub_client.get_m2m_token()
                m2m_ok = token is not None
                if m2m_ok and m2m_refused:
                    # Transition refus → 200 (ex. approbation admin) : l'état
                    # déclaré n'a pas pu partir au register, on le repousse.
                    await hub_client.sync_declared_state()
                    m2m_refused = False
                elif not m2m_ok:
                    m2m_refused = True
            if not hub_auth._jwks_available or not hub_auth._hub_reachable:
                await hub_auth.initialize()
            if hub_client.is_registered and hub_auth._jwks_available \
                    and hub_auth._hub_reachable and m2m_ok:
                attempt = 0  # sortie en succès : compteur repart de zéro
                break
            attempt = 0 if hub_client.is_registered else attempt + 1
        except asyncio.CancelledError:
            break
        except Exception as e:
            logger.debug(f"Erreur boucle reconnexion: {e}")


def start_reconnection_loop(app: FastAPI) -> bool:
    """Lance la boucle de reconnexion Hub, ou la relance si elle est terminée.

    La boucle ne tournait qu'au démarrage et s'arrête au premier succès. Le
    coupe-circuit M2M la relance quand il s'arme (hook inscrit au lifespan) :
    une app saine au boot dont le secret tourne plus tard garde ainsi son
    tick de 15 s — relecture du fichier partagé — quel que soit le palier
    (spec 2026-12-06 §6.6).

    Retourne True si une tâche a été créée, False si la boucle tournait déjà.
    """
    task = getattr(app.state, "hub_reconnect_task", None)
    if task is not None and not task.done():
        return False
    app.state.hub_reconnect_task = asyncio.create_task(hub_reconnection_loop())
    return True


async def _boot_m2m_probe(*, registered: bool, is_shared: bool) -> tuple[int, bool]:
    """Sonde M2M au boot : renvoie `(discovered_count, m2m_ok)`.

    App non enregistrée → (0, False), aucun appel. Sinon, en IS_SHARED,
    découverte des services puis — TOUJOURS — mint d'un token : une app
    `pending` sur Hub strict s'enregistre en 200 mais son mint est refusé
    (403 SA désactivé, credentials conservées). Ce mint pose
    `is_m2m_unavailable` (santé véridique) et `m2m_ok=False` déclenche
    `hub_reconnection_loop`, qui re-sonde jusqu'au premier 200 — la reprise
    après approbation est automatique.
    """
    if not registered:
        return 0, False
    discovered_count = 0
    try:
        if is_shared:
            discovered_count = len(await hub_client.discover_services())
        m2m_ok = await hub_client.get_m2m_token() is not None
    except Exception as e:
        logger.warning(f"⚠️ Erreur sonde M2M au boot: {e}")
        return discovered_count, False
    return discovered_count, m2m_ok


def create_app(
    routers: Optional[Sequence[APIRouter]] = None,
    models: Optional[Sequence[type]] = None,
    lifespan_extra: Optional[Callable[[FastAPI], Any]] = None,
    middlewares_extra: Optional[Sequence[tuple[type, dict]]] = None,
    migration_hooks: Optional[Sequence[Callable[[], Awaitable[None]]]] = None,
    settings_overrides: Optional[dict[str, Any]] = None,
    settings_extra: Optional[dict[str, tuple[type, Any]]] = None,
    services_overrides: Optional[dict[str, Any]] = None,
    setup_logging: bool = True,
    cors_methods: Optional[Sequence[str]] = None,
) -> FastAPI:
    """Construit l'application FastAPI : socle + extensions métier.

    setup_logging=True (défaut) configure le logging horodaté à l'heure
    du Hub (format ISO 8601 UTC, niveau LOG_LEVEL) pour toute l'app.
    Passer False si l'app consommatrice gère elle-même sa configuration
    de logging (cf. hub_socle.logging_config.setup_logging).

    cors_methods : liste allow_methods du CORSMiddleware (défaut
    GET/POST/PUT/DELETE/OPTIONS) — une app qui expose du PATCH passe sa
    propre liste (porté d'exemple-app 0.21.3).
    """
    if setup_logging:
        from hub_socle.logging_config import setup_logging as _setup_logging
        _setup_logging()
    _apply_settings_overrides(settings_overrides)
    register_settings_extra(settings_extra)
    from hub_socle import services as _services_registry
    from hub_socle import storage as _storage_module
    for name, impl in (services_overrides or {}).items():
        if name == "storage":
            _storage_module.storage_manager = impl
            _services_registry.register_service("storage_manager", impl)
        else:
            _services_registry.register_service(name, impl)
    settings = get_settings()

    for m in (models or []):
        if not (isinstance(m, type) and issubclass(m, Base)):
            raise TypeError(f"{m!r} n'est pas un modèle SQLAlchemy sur hub_socle.database.Base")

    @asynccontextmanager
    async def lifespan(app: FastAPI):
        startup_time = datetime.now(timezone.utc)
        logger.info(f"🚀 Démarrage de '{settings.APP_SLUG}' (socle {SOCLE_VERSION})...")
        registered = await hub_client.register()
        if not registered:
            logger.warning("⚠️ Enregistrement Hub impossible. Mode dégradé.")
        else:
            # Aligner l'horloge de logging sur l'heure du Hub (best-effort :
            # en cas d'échec le fallback heure locale UTC reste appliqué)
            await hub_client.sync_hub_time()
        await hub_auth.initialize()
        try:
            for hook in (migration_hooks or []):
                await hook()
            await init_db()
            await apply_migrations()
            logger.info("✅ Base de données initialisée")
        except Exception as e:
            logger.error(f"❌ Erreur init DB: {e}")
        discovered_count, m2m_ok = await _boot_m2m_probe(
            registered=registered, is_shared=settings.IS_SHARED)
        app.state.startup_time = startup_time
        app.state.is_registered = registered
        app.state.discovered_services_count = discovered_count
        app.state.socle_version = SOCLE_VERSION
        app.state.hub_reconnect_task = None
        if not registered or not hub_auth._jwks_available or not m2m_ok:
            app.state.hub_reconnect_task = asyncio.create_task(hub_reconnection_loop())

        # La boucle s'arrête au premier succès : le coupe-circuit M2M la
        # relance quand il s'arme (jeton 401, ré-inscription refusée), pour
        # que l'app garde son tick de 15 s (relecture du fichier partagé).
        async def _restart_on_dead_end() -> None:
            start_reconnection_loop(app)

        register_dead_end_hook(_restart_on_dead_end)
        try:
            async def _outbox_auth_provider(slug: str) -> dict:
                token = await hub_client.get_m2m_token()
                return {"Authorization": f"Bearer {token}", "X-Slug": slug} if token else {}
            outbox_service.set_auth_provider(_outbox_auth_provider)
            outbox_service.start_worker()
            app.state.cert_sync_task = asyncio.create_task(cert_sync_loop())
            app.state.hub_time_sync_task = asyncio.create_task(hub_time_sync_loop())
            if lifespan_extra is not None:
                async with lifespan_extra(app):
                    yield
            else:
                yield
        finally:
            # L'app s'arrête — ou n'a pas fini de démarrer : son hook de
            # relance ne doit pas lui survivre.
            unregister_dead_end_hook(_restart_on_dead_end)
        logger.info("🛑 Arrêt de l'application...")
        for attr in ("hub_reconnect_task", "cert_sync_task", "hub_time_sync_task"):
            t = getattr(app.state, attr, None)
            if t and not t.done():
                t.cancel()
                try:
                    await t
                except asyncio.CancelledError:
                    pass
        await outbox_service.stop_worker()
        try:
            await outbox_service.cleanup_old_messages()
        except Exception as e:
            # Shutdown résilient : la purge ne doit jamais empêcher l'arrêt
            logger.warning(f"⚠️ Purge outbox impossible à l'arrêt: {e}")
        await hub_client.close()
        await close_db()

    app = FastAPI(
        title=settings.APP_NAME,
        description=settings.APP_DESCRIPTION,
        version=APP_VERSION,
        lifespan=lifespan,
        docs_url="/api/docs",
        redoc_url="/api/redoc",
        openapi_url="/api/openapi.json",
    )
    cors_origins = os.environ.get("CORS_ORIGINS", "").split(",") if os.environ.get("CORS_ORIGINS") else [
        f"http://localhost:{settings.FRONTEND_PORT}",
        f"http://127.0.0.1:{settings.FRONTEND_PORT}",
        f"http://{settings.app_host}:{settings.FRONTEND_PORT}",
        f"https://localhost:{settings.FRONTEND_PORT + 1}",
        f"https://127.0.0.1:{settings.FRONTEND_PORT + 1}",
        f"https://{settings.app_host}:{settings.FRONTEND_PORT + 1}",
    ]
    # CatchExceptionsMiddleware doit être PLUS INTERNE que CORS : ajouté
    # d'abord, il devient le plus proche de la route — la 500 JSON qu'il
    # produit remonte ensuite dans CORSMiddleware (plus externe) et porte
    # les en-têtes CORS (porté d'exemple-app 0.21.3 ; ordre inversé = 500
    # sans en-têtes, masquée côté navigateur).
    from hub_socle.middlewares import CatchExceptionsMiddleware
    app.add_middleware(CatchExceptionsMiddleware)
    app.add_middleware(CORSMiddleware, allow_origins=cors_origins, allow_credentials=True,
                       allow_methods=list(cors_methods) if cors_methods
                       else ["GET", "POST", "PUT", "DELETE", "OPTIONS"],
                       allow_headers=["Authorization", "Content-Type"])
    for mw_class, mw_kwargs in (middlewares_extra or []):
        app.add_middleware(mw_class, **mw_kwargs)

    app.include_router(core_routes.router)
    app.include_router(docs_router)
    app.include_router(backup_router)
    app.include_router(hub_data_router)
    if settings.ENABLE_DEMO_ENDPOINTS:
        app.include_router(tests_router)
        app.include_router(test_data_router)
    app.include_router(items_router)
    app.include_router(preferences_router)
    app.include_router(m2m_router)
    for r in (routers or []):
        app.include_router(r)

    return app
