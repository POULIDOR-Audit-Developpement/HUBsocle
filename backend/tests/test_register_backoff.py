# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""Backoff d'enregistrement Hub + log 401 unique (design 2026-11-28 §4).

Incident 28/11/2026 : un atelier recyclé (fiche fantôme au registre, ni
cache `storage/.hub_credentials` ni M2M_* en env) rejouait
`POST /api/apps/register` toutes les 15 s → 3 270 401 « Token M2M requis
pour réinscrire cette application » dans l'audit. Deux défenses socle :

1. `hub_reconnection_loop` : backoff plafonné 15→30→60→120→300 s entre
   tentatives, compteur remis à zéro dès que l'app est de nouveau
   enregistrée (`is_registered` vrai / sortie en succès de la boucle) ;
2. `_do_register` : le 401 de réinscription n'est loggé ERROR qu'une
   seule fois (flag module `_register_401_logged`), les répétitions
   passent en DEBUG — flag remis à False à chaque register 200.
"""
import asyncio
import logging
from contextlib import asynccontextmanager
from types import SimpleNamespace
from unittest.mock import AsyncMock, MagicMock

import httpx
import pytest

import hub_socle.app as app_module
import hub_socle.hub_client as hub_client_module
from hub_socle.app import hub_reconnection_loop
from hub_socle.hub_client import HubClient

_REGISTER_401_DETAIL = "Token M2M requis pour réinscrire cette application"
_401_MESSAGE = "Réinscription refusée par le Hub"


# ============================================================
# OUTILS : boucle de reconnexion (délais capturés, aucun temps réel)
# ============================================================

def _fake_sleep_recorder(delays: list, stop_after: int):
    """asyncio.sleep factice : enregistre chaque délai puis, au
    `stop_after`-ième, lève CancelledError — interceptée par la boucle
    (`except asyncio.CancelledError: break`) pour en sortir proprement."""
    async def fake_sleep(delay, *args, **kwargs):
        delays.append(delay)
        if len(delays) >= stop_after:
            raise asyncio.CancelledError()
    return fake_sleep


def _patch_hub(monkeypatch, *, register_results=None):
    """Remplace hub_client/hub_auth vus par hub_socle.app.

    register_results : déroulé de booléens de register() ; à chaque True,
    `is_registered` bascule (parité HubClient.is_registered = credentials
    posées). Défaut : toujours False (échec continu).
    jwks/hub_reachable laissés False : la boucle ne casse pas sur la
    condition complète, on observe les sleeps jusqu'à CancelledError.
    """
    fake_hub = MagicMock()
    fake_hub.is_registered = False
    if register_results is None:
        fake_hub.register = AsyncMock(return_value=False)
    else:
        async def _register():
            ok = register_results.pop(0)
            if ok:
                fake_hub.is_registered = True
            return ok
        fake_hub.register = AsyncMock(side_effect=_register)
    fake_hub.get_m2m_token = AsyncMock(return_value=None)
    monkeypatch.setattr(app_module, "hub_client", fake_hub)

    fake_auth = MagicMock()
    fake_auth._jwks_available = False
    fake_auth._hub_reachable = False
    fake_auth.initialize = AsyncMock()
    monkeypatch.setattr(app_module, "hub_auth", fake_auth)
    # Tick local de la boucle (relecture du fichier partagé) et repousse
    # d'état au premier mint 200 : la boucle les attend sur le client.
    fake_hub.adopt_shared_credentials_if_changed = MagicMock(return_value=False)
    fake_hub.sync_declared_state = AsyncMock()
    return fake_hub


# ============================================================
# OUTILS : register() httpx mocké (aucun appel réseau réel)
# ============================================================

def _mk_transport(calls: list, register_statuses: list):
    """MockTransport : /api/apps/register déroule `register_statuses` dans
    l'ordre (dernier répété), tout autre appel → 404 (les push
    best-effort — deps, is_shared — l'absorbent en warning)."""
    index = {"next": 0}

    def handler(request: httpx.Request) -> httpx.Response:
        calls.append(str(request.url.path))
        if request.url.path != "/api/apps/register":
            return httpx.Response(404, content=b'{"detail": "nf"}', request=request)
        i = index["next"]
        index["next"] += 1
        status = register_statuses[min(i, len(register_statuses) - 1)]
        if status == 200:
            return httpx.Response(
                200,
                content=(b'{"credentials": {"client_id": "sa_x", '
                         b'"client_secret": "s"}, "is_new": true}'),
                request=request,
            )
        return httpx.Response(
            status,
            content=f'{{"detail": "{_REGISTER_401_DETAIL}"}}'.encode(),
            request=request,
        )

    return httpx.MockTransport(handler)


@pytest.fixture
def fresh_register_client(tmp_path, monkeypatch):
    """HubClient neuf sans cache ni env : register() va toujours jusqu'au
    POST /api/apps/register (mocké). Flag 401 module remis à zéro, puis
    restauré (état d'avant s'il existait, sinon attribut retiré)."""
    monkeypatch.setattr(hub_client_module, "CREDENTIALS_FILE",
                        str(tmp_path / ".hub_credentials"))
    hub = HubClient()
    hub._credentials = None
    # Court-circuit du cache fichier : le test maîtrise chaque statut HTTP.
    hub._load_credentials_from_file = lambda: False
    saved_flag = getattr(hub_client_module, "_register_401_logged", None)
    hub_client_module._register_401_logged = False
    yield hub
    if saved_flag is None:
        hub_client_module.__dict__.pop("_register_401_logged", None)
    else:
        hub_client_module._register_401_logged = saved_flag


# ============================================================
# S1a — backoff de hub_reconnection_loop (hub_socle.app)
# ============================================================

@pytest.mark.asyncio
async def test_backoff_sequence_grows_and_caps(monkeypatch):
    """Échec continu : délais 15→30→60→120→300 s puis plafond à 300 s."""
    # Contrat plan : constante module, nom et valeurs exacts.
    assert app_module._BACKOFF_STEPS == (15, 30, 60, 120, 300)
    _patch_hub(monkeypatch)
    delays: list = []
    monkeypatch.setattr(app_module.asyncio, "sleep",
                        _fake_sleep_recorder(delays, stop_after=6))
    await hub_reconnection_loop()
    assert delays == [15, 30, 60, 120, 300, 300]


@pytest.mark.asyncio
async def test_backoff_resets_on_success(monkeypatch):
    """2 échecs puis ré-enregistrement réussi : le délai suivant repart
    à 15 s (reset dès que `is_registered` redevient vrai)."""
    _patch_hub(monkeypatch, register_results=[False, False, True])
    delays: list = []
    monkeypatch.setattr(app_module.asyncio, "sleep",
                        _fake_sleep_recorder(delays, stop_after=4))
    await hub_reconnection_loop()
    assert delays == [15, 30, 60, 15]


@pytest.mark.asyncio
async def test_reconnection_loop_probes_m2m_even_when_not_shared(monkeypatch):
    """App enregistrée (IS_SHARED=false, défaut) dont le mint est refusé (app
    pending Hub strict) : la boucle re-sonde le M2M à chaque tour."""
    hub = _patch_hub(monkeypatch, register_results=[True])
    hub.get_m2m_token = AsyncMock(return_value=None)
    delays: list = []
    monkeypatch.setattr(app_module.asyncio, "sleep", _fake_sleep_recorder(delays, stop_after=4))
    await hub_reconnection_loop()
    assert hub.get_m2m_token.await_count == 3, "la sonde M2M de la boucle ne doit pas dépendre de IS_SHARED"
    assert delays == [15, 15, 15, 15], "app enregistrée : compteur d'échecs au palier minimal"


def _patch_hub_ready_auth(monkeypatch, *, register_results):
    """Comme _patch_hub, mais hub_auth joignable (jwks + reachable) : la boucle
    ne casse alors plus que sur m2m_ok."""
    fake_hub = _patch_hub(monkeypatch, register_results=register_results)
    fake_auth = app_module.hub_auth
    fake_auth._jwks_available = True
    fake_auth._hub_reachable = True
    return fake_hub


@pytest.mark.asyncio
async def test_reconnection_loop_pushes_declared_state_once_after_refusal(monkeypatch):
    """App pending : l'état déclaré (depends.yaml + is_shared) n'a pas pu partir
    au register (mint 403). Au premier mint 200, la boucle le repousse UNE fois
    puis se termine."""
    hub = _patch_hub_ready_auth(monkeypatch, register_results=[True])
    hub.get_m2m_token = AsyncMock(side_effect=[None, "tok"])
    hub.sync_declared_state = AsyncMock()
    delays: list = []
    monkeypatch.setattr(app_module.asyncio, "sleep", _fake_sleep_recorder(delays, stop_after=5))
    await hub_reconnection_loop()
    assert hub.get_m2m_token.await_count == 2
    assert hub.sync_declared_state.await_count == 1, "l'état déclaré doit être repoussé au premier mint 200"
    assert delays == [15, 15]

@pytest.mark.asyncio
async def test_reconnection_loop_no_state_push_when_m2m_never_refused(monkeypatch):
    """jwks indisponible au boot mais mint 200 d'emblée : l'état a été poussé au
    register, la boucle ne le repousse pas."""
    hub = _patch_hub(monkeypatch, register_results=[True])
    hub.get_m2m_token = AsyncMock(return_value="tok")
    hub.sync_declared_state = AsyncMock()
    fake_auth = app_module.hub_auth                       # jwks / reachable False
    delays: list = []
    async def _sleep_then_jwks_ok(delay, *args, **kwargs):
        delays.append(delay)
        if len(delays) >= 2:
            fake_auth._jwks_available = True
            fake_auth._hub_reachable = True
        if len(delays) >= 5:
            raise asyncio.CancelledError()
    monkeypatch.setattr(app_module.asyncio, "sleep", _sleep_then_jwks_ok)
    await hub_reconnection_loop()
    assert hub.sync_declared_state.await_count == 0
    assert delays == [15, 15]


# ============================================================
# S1c — tick local de 15 s et relance à l'impasse M2M (spec 2026-12-06 §6.6)
# ============================================================

async def test_loop_reloads_shared_file_each_tick(monkeypatch):
    """App enregistrée : période fixe de 15 s, et chaque tick relit le
    fichier partagé (une réparation poussée par le Hub est adoptée en 15 s,
    quel que soit le palier du coupe-circuit). La boucle sort par `break` à
    l'annulation — pas de CancelledError remonté (contrat des tests ci-dessus)."""
    delays: list = []
    monkeypatch.setattr(app_module.asyncio, "sleep", _fake_sleep_recorder(delays, stop_after=4))
    fake_hub = _patch_hub(monkeypatch)
    fake_hub.is_registered = True
    await hub_reconnection_loop()
    assert delays == [15, 15, 15, 15]
    assert fake_hub.adopt_shared_credentials_if_changed.call_count == 3


async def test_loop_exits_after_adoption_then_success(monkeypatch):
    delays: list = []
    monkeypatch.setattr(app_module.asyncio, "sleep", _fake_sleep_recorder(delays, stop_after=5))
    # _patch_hub_ready_auth rappelle _patch_hub (nouveau fake_hub) : la
    # configuration du client se pose sur l'objet qu'il retourne.
    fake_hub = _patch_hub_ready_auth(monkeypatch, register_results=[True])
    fake_hub.is_registered = True
    fake_hub.adopt_shared_credentials_if_changed = MagicMock(side_effect=[False, True])
    fake_hub.get_m2m_token = AsyncMock(side_effect=[None, "tok"])
    await hub_reconnection_loop()                       # sort par succès, sans CancelledError
    assert delays == [15, 15]


async def test_start_reconnection_loop_creates_task_once(monkeypatch):
    started = asyncio.Event()

    async def fake_loop():
        started.set()
        await asyncio.Event().wait()

    monkeypatch.setattr(app_module, "hub_reconnection_loop", fake_loop)
    ns = SimpleNamespace(state=SimpleNamespace(hub_reconnect_task=None))
    try:
        assert app_module.start_reconnection_loop(ns) is True
        await asyncio.wait_for(started.wait(), timeout=1)
        assert app_module.start_reconnection_loop(ns) is False
        assert ns.state.hub_reconnect_task is not None
    finally:
        ns.state.hub_reconnect_task.cancel()


async def test_lifespan_unregisters_dead_end_hook_on_shutdown():
    """Le hook de relance vit à la durée de l'app : un lifespan terminé ne
    doit pas laisser de hook inscrit, sinon chaque armement du coupe-circuit
    relancerait une boucle de reconnexion sur une app arrêtée."""
    from hub_socle import create_app
    app = create_app()
    hooks = hub_client_module._dead_end_hooks
    before = len(hooks)
    async with app.router.lifespan_context(app):
        assert len(hooks) == before + 1, "le lifespan inscrit le hook de relance"
    assert len(hooks) == before, "l'arrêt de l'app retire son hook"


async def _stop_background(app):
    """Un lifespan sorti sur exception n'exécute pas son arrêt : arrêter ici
    ce qu'il a lancé (tâches de fond, worker outbox) pour ne rien laisser
    fuir dans le reste de la suite."""
    for attr in ("hub_reconnect_task", "cert_sync_task", "hub_time_sync_task"):
        task = getattr(app.state, attr, None)
        if task and not task.done():
            task.cancel()
            try:
                await task
            except asyncio.CancelledError:
                pass
    await app_module.outbox_service.stop_worker()


async def test_lifespan_removes_dead_end_hook_when_body_raises_at_entry():
    """Le corps du lifespan lève dès son entrée : le hook de relance est
    retiré quand même (retrait dans un `finally`)."""
    from hub_socle import create_app
    app = create_app()
    hooks = hub_client_module._dead_end_hooks
    before = list(hooks)
    try:
        with pytest.raises(RuntimeError, match="dès l'entrée du corps"):
            async with app.router.lifespan_context(app):
                assert len(hooks) == len(before) + 1, "le lifespan inscrit le hook de relance"
                raise RuntimeError("le corps lève dès l'entrée du corps")
        assert list(hooks) == before, "le hook de l'app ne doit pas survivre à un lifespan en échec"
    finally:
        await _stop_background(app)


async def test_lifespan_removes_dead_end_hook_when_startup_raises_after_registration():
    """Le démarrage lève APRÈS l'inscription du hook (le lifespan_extra de
    l'app ne démarre pas) : le hook est retiré quand même, sinon chaque
    armement du coupe-circuit relancerait une boucle sur une app morte."""
    from hub_socle import create_app

    @asynccontextmanager
    async def extra(app):
        raise RuntimeError("extension de l'app indisponible")
        yield  # pragma: no cover

    app = create_app(lifespan_extra=extra)
    hooks = hub_client_module._dead_end_hooks
    before = list(hooks)
    try:
        with pytest.raises(RuntimeError, match="indisponible"):
            async with app.router.lifespan_context(app):
                raise AssertionError("un lifespan_extra défaillant ne doit pas livrer la main")
        assert list(hooks) == before, "le hook de l'app ne doit pas survivre à un démarrage en échec"
    finally:
        await _stop_background(app)


async def test_loop_registers_after_adoption_filled_empty_memory(monkeypatch):
    """Mémoire vide au départ, fichier partagé pourvu entre-temps : le tick
    adopte et l'app devient « enregistrée » — la boucle doit quand même
    passer par register(), qui pousse l'état déclaré (depends.yaml,
    is_shared) et réinscrit sur changement de version. Sans lui, rien de
    tout cela ne part avant un redémarrage."""
    delays: list = []
    monkeypatch.setattr(app_module.asyncio, "sleep", _fake_sleep_recorder(delays, stop_after=3))
    fake_hub = _patch_hub(monkeypatch)                  # is_registered False au départ
    order: list = []

    def _adopt():
        if fake_hub.is_registered:
            return False
        order.append("adopt")
        fake_hub.is_registered = True                   # le fichier partagé a pourvu la mémoire vide
        return True

    fake_hub.adopt_shared_credentials_if_changed = MagicMock(side_effect=_adopt)
    fake_hub.register = AsyncMock(side_effect=lambda: order.append("register") or True)
    fake_hub.get_m2m_token = AsyncMock(side_effect=lambda: order.append("token") or "tok")

    await hub_reconnection_loop()

    assert fake_hub.register.await_count == 1, "l'adoption ne doit pas court-circuiter register()"
    assert order[:3] == ["adopt", "register", "token"], "register() passe avant la suite du tour"
    assert order.count("token") == 2, "la boucle poursuit normalement (sonde M2M à chaque tour)"
    assert delays == [15, 15, 15], "app enregistrée : compteur d'échecs au palier minimal"


# ============================================================
# S1b — log 401 unique dans _do_register (hub_socle.hub_client)
# ============================================================

def _error_records(caplog) -> list:
    return [r for r in caplog.records
            if r.levelno == logging.ERROR and _401_MESSAGE in r.getMessage()]


def _debug_records(caplog) -> list:
    return [r for r in caplog.records
            if r.levelno == logging.DEBUG and _401_MESSAGE in r.getMessage()]


@pytest.mark.asyncio
async def test_register_401_logged_once(fresh_register_client, caplog):
    """401 répété : 1ʳᵉ occurrence en ERROR, la suivante en DEBUG."""
    hub = fresh_register_client
    client = httpx.AsyncClient(transport=_mk_transport([], [401, 401]))
    hub._get_client = AsyncMock(return_value=client)
    with caplog.at_level(logging.DEBUG, logger="hub_socle.hub_client"):
        assert await hub.register() is False
        assert await hub.register() is False
    assert len(_error_records(caplog)) == 1, (
        "le 401 de réinscription ne doit être loggé ERROR qu'une seule fois")
    assert len(_debug_records(caplog)) == 1, (
        "les 401 suivants doivent passer en DEBUG")


@pytest.mark.asyncio
async def test_register_success_resets_401_flag(fresh_register_client, caplog):
    """Un register 200 remet le flag à False : le 401 suivant re-logge
    en ERROR (nouvel incident, nouveau diagnostic lisible)."""
    hub = fresh_register_client
    client = httpx.AsyncClient(transport=_mk_transport([], [401, 200, 401]))
    hub._get_client = AsyncMock(return_value=client)
    with caplog.at_level(logging.DEBUG, logger="hub_socle.hub_client"):
        assert await hub.register() is False
        assert hub_client_module._register_401_logged is True
        assert await hub.register() is True
        assert hub_client_module._register_401_logged is False, \
            "un register réussi doit réinitialiser le flag 401"
        assert await hub.register() is False
        assert hub_client_module._register_401_logged is True
    assert len(_error_records(caplog)) == 2, (
        "après un succès, un nouveau 401 doit re-logger en ERROR")
