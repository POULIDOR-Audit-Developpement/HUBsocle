# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""Coupe-circuit de l'impasse M2M (spec 2026-12-06 §6.6, livraison 1).

Impasse = identifiants en mémoire, mais jeton 401 PUIS ré-inscription 401
(« Token M2M requis pour réinscrire cette application »). Avant : chaque
cycle applicatif refaisait 2 mints + 1 register, toutes les 15 s, et un
ERROR par cycle.

La règle : la branche 401 en échec pose le cooldown M2M existant
(`_m2m_cooldown_until`) sur les paliers 15, 30, 60, 120, 300, 600, 1200,
puis 1800 s (gigue ± 20 %), comptés par `_m2m_401_strikes` — distinct des
strikes 403 (`test_hub_client_403_cooldown.py`, inchangé). Compteur remis
à zéro au premier jeton 200.

Tout resync en échec — après un 401 du mint comme d'un appel applicatif —
est conclu par une conclusion unique (`_conclude_failed_resync`) : un seul
ERROR informatif par épisode (cause et délai armé), un armement, les hooks
de relance de la boucle.
"""
import asyncio
import contextlib
from datetime import datetime, timezone
import logging
import re
from unittest.mock import AsyncMock, patch

import httpx
import pytest

import hub_socle.app as app_module
from hub_socle.config import get_settings
import hub_socle.hub_client as hub_client_module
from hub_socle.hub_client import hub_client, HubCredentials


def _reply(request: httpx.Request, state: dict) -> httpx.Response:
    """Réponse du Hub factice. Jeton : `state["token"]` à chaque appel
    (200 → « tok.ok »). Tout autre chemin (ré-inscription, appel applicatif) :
    `state["register"]` (défaut 401), ou une erreur réseau quand
    `state["register_unreachable"]` est vrai."""
    details = {
        403: "Service account désactivé",
        401: "Identifiants service account invalides",
    }
    if request.url.path == "/api/auth/token":
        status = state["token"]
        if status == 200:
            return httpx.Response(200, content=b'{"access_token": "tok.ok", "expires_at": "2099-01-01T00:00:00Z"}', request=request)
        return httpx.Response(status, content=f'{{"detail": "{details.get(status, "refusé")}"}}'.encode("utf-8"), request=request)
    if state.get("register_unreachable"):
        raise httpx.ConnectError("Hub injoignable", request=request)
    status = state.get("register", 401)
    detail = "Token M2M requis pour réinscrire cette application" if status == 401 else "refuse"
    return httpx.Response(status, content=f'{{"detail": "{detail}"}}', request=request)


def _mk_transport(calls: list, state: dict):
    """Jeton : state["token"] à chaque appel ; ré-inscription : toujours 401.
    calls reçoit (chemin, corps décodé) pour vérifier le secret envoyé."""
    def handler(request: httpx.Request) -> httpx.Response:
        calls.append((str(request.url.path), request.content.decode("utf-8", "replace")))
        return _reply(request, state)
    return httpx.MockTransport(handler)


class _Gate:
    """Requête tenue EN VOL par le transport : `arrived` se pose à son
    arrivée, elle attend `release` avant d'être répondue. Le test agit donc
    pendant que la requête (un resync, un mint) est réellement en vol —
    déterministe, sans maquette de `_auto_resync`."""

    def __init__(self):
        self.arrived = asyncio.Event()
        self.release = asyncio.Event()


def _mk_gated_transport(calls: list, state: dict, gates: dict):
    """Même Hub factice que `_mk_transport`, avec des portes : `gates`
    associe un chemin à une `_Gate` ; la PREMIÈRE requête de ce chemin est
    tenue jusqu'à sa libération, les suivantes sont répondues normalement."""
    pending = dict(gates)

    async def handler(request: httpx.Request) -> httpx.Response:
        calls.append((str(request.url.path), request.content.decode("utf-8", "replace")))
        gate = pending.pop(str(request.url.path), None)
        if gate is not None:
            gate.arrived.set()
            await gate.release.wait()
        return _reply(request, state)
    return httpx.MockTransport(handler)


async def _while_held(coro, gate: _Gate, action):
    """Lance `coro` en tâche, attend que sa requête tenue soit en vol, exécute
    `action` pendant ce temps, libère la requête et rend le résultat."""
    task = asyncio.create_task(coro)
    try:
        await asyncio.wait_for(gate.arrived.wait(), timeout=1)
        action()
        gate.release.set()
        return await asyncio.wait_for(task, timeout=1)
    finally:
        if not task.done():
            task.cancel()
            with contextlib.suppress(asyncio.CancelledError):
                await task


def _with_transport(transport):
    """Même isolement réseau que test_hub_client_403_cooldown.py."""
    client = httpx.AsyncClient(transport=transport)
    return patch.object(hub_client, "_get_client", AsyncMock(return_value=client))


def _time_passes(hub) -> None:
    """Le temps passe : cooldown, horodatage de resync et token en cache expirés."""
    hub._m2m_cooldown_until = None
    hub._last_resync_attempt = None
    hub._credentials.access_token = None
    hub._credentials.token_expires_at = None


@pytest.fixture
def dead_end_isolation(monkeypatch, tmp_path):
    """État du singleton isolé et restauré en fin de test : fichier
    d'identifiants et fichier de verrou dans tmp_path, mémoire pourvue,
    cooldown, compteur de resync et flags remis à zéro. Les sommeils restent
    réels — requis par tout test qui fait tourner le vrai lifespan de
    create_app (ses boucles de fond dorment vraiment)."""
    saved = (hub_client._credentials, hub_client._m2m_cooldown_until, hub_client._m2m_403_strikes,
             hub_client._m2m_unavailable, hub_client._last_resync_attempt, hub_client._resync_count,
             getattr(hub_client, "_m2m_401_strikes", 0), getattr(hub_client, "_dead_end_logged", False))
    monkeypatch.setattr(hub_client_module, "CREDENTIALS_FILE", str(tmp_path / ".hub_credentials"))
    monkeypatch.setattr(hub_client_module, "REGISTER_LOCK_FILE", str(tmp_path / ".hub_register.lock"))
    (tmp_path / ".hub_credentials").write_text("sa_incident\nsecret\ntest\n")
    hub_client._m2m_cooldown_until = None
    hub_client._m2m_403_strikes = 0
    hub_client._m2m_unavailable = False
    hub_client._last_resync_attempt = None
    hub_client._resync_count = 0
    hub_client._m2m_401_strikes = 0
    hub_client._dead_end_logged = False
    hub_client._credentials = HubCredentials(client_id="sa_incident", client_secret="secret", version="test")
    yield hub_client
    (hub_client._credentials, hub_client._m2m_cooldown_until, hub_client._m2m_403_strikes,
     hub_client._m2m_unavailable, hub_client._last_resync_attempt, hub_client._resync_count,
     hub_client._m2m_401_strikes, hub_client._dead_end_logged) = saved


@pytest.fixture
def dead_end_client(dead_end_isolation, monkeypatch):
    """dead_end_isolation, plus : sommeils du client neutralisés (backoff de
    retry) et gigue neutralisée — les paliers sont alors exacts."""
    monkeypatch.setattr(hub_client_module.asyncio, "sleep", AsyncMock(return_value=None))
    monkeypatch.setattr(hub_client_module, "_apply_jitter", lambda seconds: seconds, raising=False)
    return dead_end_isolation


def _cooldown_s(hub) -> float:
    return (hub._m2m_cooldown_until - datetime.now(timezone.utc)).total_seconds()


async def test_dead_end_cooldown_follows_steps(dead_end_client):
    calls: list = []
    with _with_transport(_mk_transport(calls, {"token": 401})):
        durations = []
        for _ in range(9):
            assert await hub_client.get_m2m_token() is None
            durations.append(_cooldown_s(hub_client))
            _time_passes(hub_client)
    assert durations == pytest.approx([15, 30, 60, 120, 300, 600, 1200, 1800, 1800], abs=1)
    assert hub_client._m2m_401_strikes == 9
    assert [p for p, _ in calls].count("/api/auth/token") == 18   # 2 mints par cycle
    assert [p for p, _ in calls].count("/api/apps/register") == 9


async def test_dead_end_cooldown_is_jittered(dead_end_client, monkeypatch):
    """La gigue s'applique bien au palier armé : avec `_apply_jitter` doublant
    le délai (au lieu de le neutraliser, comme le fait la fixture), le palier 1
    (15 s) pose un cooldown de 30 s."""
    monkeypatch.setattr(hub_client_module, "_apply_jitter", lambda seconds: seconds * 2)
    calls: list = []
    with _with_transport(_mk_transport(calls, {"token": 401})):
        assert await hub_client.get_m2m_token() is None
    assert _cooldown_s(hub_client) == pytest.approx(30, abs=1)


async def test_dead_end_cooldown_blocks_every_resync_path(dead_end_client):
    calls: list = []
    with _with_transport(_mk_transport(calls, {"token": 401})):
        assert await hub_client.get_m2m_token() is None
        assert await hub_client.get_m2m_token() is None
        assert await hub_client._auto_resync() is False
    assert [p for p, _ in calls].count("/api/auth/token") == 2
    assert [p for p, _ in calls].count("/api/apps/register") == 1
    assert hub_client.is_m2m_unavailable is True


async def test_first_200_resets_401_strikes(dead_end_client):
    calls: list = []
    state = {"token": 401}
    with _with_transport(_mk_transport(calls, state)):
        assert await hub_client.get_m2m_token() is None
        _time_passes(hub_client)
        state["token"] = 200
        assert await hub_client.get_m2m_token() == "tok.ok"
    assert hub_client._m2m_401_strikes == 0
    assert hub_client._m2m_cooldown_until is None


async def test_403_during_401_dead_end_shares_cooldown_keeps_counters_apart(dead_end_client):
    calls: list = []
    state = {"token": 401}
    with _with_transport(_mk_transport(calls, state)):
        assert await hub_client.get_m2m_token() is None          # impasse 401 : strike 401 = 1
        _time_passes(hub_client)
        state["token"] = 403
        assert await hub_client.get_m2m_token() is None          # 403 : cooldown partagé
    assert hub_client._m2m_401_strikes == 1
    assert hub_client._m2m_403_strikes == 1
    assert 59 <= _cooldown_s(hub_client) <= 61
    assert [p for p, _ in calls].count("/api/apps/register") == 1   # celle du cycle 401, aucune pendant le 403


def test_apply_jitter_stays_within_20_percent(monkeypatch):
    monkeypatch.setattr(hub_client_module.random, "uniform", lambda a, b: b)
    assert hub_client_module._apply_jitter(15) == pytest.approx(18.0)
    monkeypatch.setattr(hub_client_module.random, "uniform", lambda a, b: a)
    assert hub_client_module._apply_jitter(15) == pytest.approx(12.0)


# ---------------------------------------------------------------
# Relecture locale du fichier partagé — adoption, jamais throttlée
# ---------------------------------------------------------------

async def test_tick_adopts_pushed_credentials_and_lifts_cooldown(dead_end_client, tmp_path):
    calls: list = []
    state = {"token": 401}
    with _with_transport(_mk_transport(calls, state)):
        assert await hub_client.get_m2m_token() is None                 # impasse : cooldown posé
        (tmp_path / ".hub_credentials").write_text("sa_incident\nsecret-neuf\ntest\n")
        state["token"] = 200
        assert hub_client.adopt_shared_credentials_if_changed() is True
        assert await hub_client.get_m2m_token() == "tok.ok"
    assert hub_client._m2m_cooldown_until is None
    assert hub_client._m2m_401_strikes == 0
    assert any("secret-neuf" in body for path, body in calls if path == "/api/auth/token")
    assert all("/api/apps/register" != path for path, _ in calls[-1:])


async def test_get_m2m_token_adopts_during_cooldown_without_tick(dead_end_client, tmp_path):
    calls: list = []
    state = {"token": 401}
    with _with_transport(_mk_transport(calls, state)):
        assert await hub_client.get_m2m_token() is None
        (tmp_path / ".hub_credentials").write_text("sa_incident\nsecret-neuf\ntest\n")
        state["token"] = 200
        assert await hub_client.get_m2m_token() == "tok.ok"              # cooldown levé par l'adoption
    assert any("secret-neuf" in body for path, body in calls if path == "/api/auth/token")


async def test_adopt_is_noop_when_file_unchanged(dead_end_client):
    assert hub_client.adopt_shared_credentials_if_changed() is False
    assert hub_client._credentials.client_secret == "secret"


async def test_adopted_secret_still_invalid_restarts_at_step_one(dead_end_client, tmp_path):
    calls: list = []
    with _with_transport(_mk_transport(calls, {"token": 401})):
        assert await hub_client.get_m2m_token() is None
        (tmp_path / ".hub_credentials").write_text("sa_incident\nsecret-faux\ntest\n")
        assert hub_client.adopt_shared_credentials_if_changed() is True
        assert hub_client._m2m_401_strikes == 0
        assert await hub_client.get_m2m_token() is None
    assert hub_client._m2m_401_strikes == 1
    assert _cooldown_s(hub_client) == pytest.approx(15, abs=1)


async def test_adoption_resets_403_strikes(dead_end_client, tmp_path):
    """Même remise à zéro pour les strikes 403 : après un 403 « SA
    désactivé » (palier 1 = 60 s), l'adoption d'un fichier corrigé fait
    repartir un nouveau 403 au palier 1 — pas au palier 2 (120 s)."""
    calls: list = []
    with _with_transport(_mk_transport(calls, {"token": 403})):
        assert await hub_client.get_m2m_token() is None
        assert _cooldown_s(hub_client) == pytest.approx(60, abs=1)
        (tmp_path / ".hub_credentials").write_text("sa_incident\nsecret-neuf\ntest\n")
        assert hub_client.adopt_shared_credentials_if_changed() is True
        assert await hub_client.get_m2m_token() is None
    assert _cooldown_s(hub_client) == pytest.approx(60, abs=1)


# ---------------------------------------------------------------
# Journal : un seul ERROR par épisode d'impasse, puis DEBUG
# ---------------------------------------------------------------

async def test_dead_end_logs_error_once_then_debug(dead_end_client, caplog):
    caplog.set_level(logging.DEBUG, logger="hub_socle.hub_client")
    calls: list = []
    with _with_transport(_mk_transport(calls, {"token": 401})):
        for _ in range(3):
            assert await hub_client.get_m2m_token() is None
            _time_passes(hub_client)
    errors = [r for r in caplog.records if r.levelno == logging.ERROR and "Resync échoué" in r.getMessage()]
    debugs = [r for r in caplog.records if r.levelno == logging.DEBUG and "Resync échoué" in r.getMessage()]
    assert len(errors) == 1
    assert len(debugs) == 2


async def test_dead_end_error_announces_cause_and_delay_before_next_try(dead_end_client, caplog):
    """L'ERROR d'épisode dit sa cause (jeton M2M refusé 401, ré-inscription
    refusée : identifiants orphelins) et le délai avant la nouvelle tentative
    — celui du palier réellement armé. Gigue neutralisée : 15 s au premier
    épisode, puis 30 s et 60 s pour les répétitions, restées en DEBUG."""
    caplog.set_level(logging.DEBUG, logger="hub_socle.hub_client")
    calls: list = []
    with _with_transport(_mk_transport(calls, {"token": 401})):
        for _ in range(3):
            assert await hub_client.get_m2m_token() is None
            _time_passes(hub_client)
    episode = [r for r in caplog.records if "Resync échoué" in r.getMessage()]
    assert [r.levelno for r in episode] == [logging.ERROR, logging.DEBUG, logging.DEBUG]
    first = episode[0].getMessage()
    assert "401" in first
    assert "ré-inscription refusée" in first
    assert "nouvelle tentative dans 15s" in first
    assert "nouvelle tentative dans 30s" in episode[1].getMessage()
    assert "nouvelle tentative dans 60s" in episode[2].getMessage()


async def test_dead_end_error_is_rearmed_after_success(dead_end_client, caplog):
    caplog.set_level(logging.DEBUG, logger="hub_socle.hub_client")
    calls: list = []
    state = {"token": 401}
    with _with_transport(_mk_transport(calls, state)):
        assert await hub_client.get_m2m_token() is None
        _time_passes(hub_client)
        state["token"] = 200
        assert await hub_client.get_m2m_token() == "tok.ok"
        _time_passes(hub_client)
        state["token"] = 401
        assert await hub_client.get_m2m_token() is None
    errors = [r for r in caplog.records if r.levelno == logging.ERROR and "Resync échoué" in r.getMessage()]
    assert len(errors) == 2


async def test_dead_end_error_is_rearmed_after_adoption(dead_end_client, tmp_path, caplog):
    """L'adoption d'un fichier partagé corrigé clôt l'épisode : si le secret
    adopté est encore refusé, c'est un nouvel épisode — son ERROR repart."""
    caplog.set_level(logging.DEBUG, logger="hub_socle.hub_client")
    calls: list = []
    with _with_transport(_mk_transport(calls, {"token": 401})):
        assert await hub_client.get_m2m_token() is None
        (tmp_path / ".hub_credentials").write_text("sa_incident\nsecret-neuf\ntest\n")
        assert hub_client.adopt_shared_credentials_if_changed() is True
        _time_passes(hub_client)
        assert await hub_client.get_m2m_token() is None
    errors = [r for r in caplog.records if r.levelno == logging.ERROR and "Resync échoué" in r.getMessage()]
    assert len(errors) == 2


# ---------------------------------------------------------------
# Course entre une adoption et une récupération en vol : l'échec qui
# arrive après le remplacement des identifiants en mémoire ne conclut
# pas l'impasse (ni armement, ni journal d'épisode).
# ---------------------------------------------------------------

def _adopt_corrected_file(tmp_path) -> None:
    """Le tick de la boucle pendant que la récupération est en vol : le
    fichier partagé corrigé est adopté — le secret en mémoire change."""
    (tmp_path / ".hub_credentials").write_text("sa_incident\nsecret-neuf\ntest\n")
    assert hub_client.adopt_shared_credentials_if_changed() is True


def _episode_records(caplog) -> list:
    """Toutes les lignes d'épisode « Resync échoué », tout niveau."""
    return [r for r in caplog.records if "Resync échoué" in r.getMessage()]


def _episode_errors(caplog) -> list:
    """Les lignes d'épisode « Resync échoué » passées en ERROR."""
    return [r for r in caplog.records
            if r.levelno == logging.ERROR and "Resync échoué" in r.getMessage()]


async def test_adoption_during_in_flight_resync_does_not_arm_dead_end(dead_end_client, tmp_path, caplog):
    """Le resync est RÉELLEMENT en vol : sa ré-inscription est tenue par le
    transport, le tick adopte le fichier corrigé pendant ce temps, puis le
    refus (401) arrive. Il porte sur des identifiants qui ne sont plus en
    mémoire : rien n'est armé, aucun épisode n'est journalisé."""
    caplog.set_level(logging.DEBUG, logger="hub_socle.hub_client")
    calls: list = []
    gate = _Gate()                                  # la ré-inscription du resync, tenue en vol
    with _with_transport(_mk_gated_transport(calls, {"token": 401}, {"/api/apps/register": gate})):
        result = await _while_held(hub_client.get_m2m_token(), gate,
                                   lambda: _adopt_corrected_file(tmp_path))
    assert result is None
    assert [path for path, _ in calls][:3] == [
        "/api/auth/token", "/api/auth/token", "/api/apps/register"], "un vrai resync a été tenté"
    assert hub_client._m2m_cooldown_until is None
    assert hub_client._m2m_401_strikes == 0
    assert hub_client.is_m2m_unavailable is False
    assert _episode_records(caplog) == []


async def test_after_lost_race_next_tick_mints_with_adopted_secret(dead_end_client, tmp_path):
    calls: list = []
    state = {"token": 401}
    gate = _Gate()
    with _with_transport(_mk_gated_transport(calls, state, {"/api/apps/register": gate})):
        assert await _while_held(hub_client.get_m2m_token(), gate,
                                 lambda: _adopt_corrected_file(tmp_path)) is None
        state["token"] = 200
        assert await hub_client.get_m2m_token() == "tok.ok"            # le tick suivant, sans attendre un cooldown
    assert calls[-1][0] == "/api/auth/token"
    assert "secret-neuf" in calls[-1][1]


async def test_404_path_fires_dead_end_hooks(dead_end_client, monkeypatch, caplog):
    """Voie 404 : la récupération vide la mémoire (app disparue du Hub) puis la
    ré-inscription est refusée (401). L'impasse est conclue comme les autres :
    coupe-circuit armé, ERROR informatif, et hook de relance — c'est la boucle
    de reconnexion, relancée par le hook, qui réinscrit une app sans identifiants."""
    monkeypatch.setattr(hub_client_module, "_register_401_logged", False)
    caplog.set_level(logging.DEBUG, logger="hub_socle.hub_client")
    calls: list = []
    register_statuses = iter([404, 401])
    fired: list = []

    async def hook():
        fired.append("relance")

    def handler(request: httpx.Request) -> httpx.Response:
        calls.append(str(request.url.path))
        if request.url.path == "/api/auth/token":
            return httpx.Response(401, content=b'{"detail": "Identifiants service account invalides"}', request=request)
        return httpx.Response(next(register_statuses, 401), content=b'{"detail": "refuse"}', request=request)

    hub_client_module._dead_end_hooks.clear()
    hub_client_module.register_dead_end_hook(hook)
    try:
        with _with_transport(httpx.MockTransport(handler)):
            assert await hub_client.get_m2m_token() is None
    finally:
        hub_client_module._dead_end_hooks.clear()
    assert hub_client._credentials is None
    assert fired == ["relance"], "la voie 404 relance la boucle de reconnexion comme toute impasse"
    assert hub_client._m2m_401_strikes == 1
    assert _cooldown_s(hub_client) == pytest.approx(15, abs=1)
    assert hub_client.is_m2m_unavailable is True
    errors = [r.getMessage() for r in _episode_errors(caplog)]
    assert len(errors) == 1
    assert "ré-inscription refusée" in errors[0]


def _cached_token(hub) -> None:
    """Jeton en cache encore valide : aucun mint, l'épisode commence par l'appel."""
    hub._credentials.access_token = "tok.en.cache"
    hub._credentials.token_expires_at = datetime(2099, 1, 1, tzinfo=timezone.utc)


async def test_call_hub_endpoint_resync_race_does_not_log_episode(dead_end_client, tmp_path, caplog):
    caplog.set_level(logging.DEBUG, logger="hub_socle.hub_client")
    calls: list = []
    _cached_token(hub_client)
    gate = _Gate()
    with _with_transport(_mk_gated_transport(calls, {"token": 200}, {"/api/apps/register": gate})):
        result = await _while_held(hub_client.call_hub_endpoint("/api/apps/me/shared", method="PUT"), gate,
                                   lambda: _adopt_corrected_file(tmp_path))
    assert result is None
    assert _episode_errors(caplog) == []
    assert hub_client._m2m_cooldown_until is None


async def test_call_discovered_service_resync_race_does_not_log_episode(dead_end_client, tmp_path, caplog):
    caplog.set_level(logging.DEBUG, logger="hub_socle.hub_client")
    calls: list = []
    _cached_token(hub_client)
    peer = hub_client_module.DiscoveredService(slug="peer", name="Peer", api_url="http://peer:9000")
    gate = _Gate()
    with _with_transport(_mk_gated_transport(calls, {"token": 200}, {"/api/apps/register": gate})), \
            patch.object(hub_client, "get_service_by_slug", AsyncMock(return_value=peer)):
        result = await _while_held(hub_client.call_discovered_service("peer", "/api/x"), gate,
                                   lambda: _adopt_corrected_file(tmp_path))
    assert result is None
    assert _episode_errors(caplog) == []
    assert hub_client._m2m_cooldown_until is None


# ---------------------------------------------------------------
# Hooks : la boucle de reconnexion est relancée quand le coupe-circuit s'arme
# ---------------------------------------------------------------

async def test_dead_end_hook_restarts_reconnection_loop(dead_end_client):
    calls: list = []
    started: list = []

    async def hook():
        started.append("started")

    hub_client_module._dead_end_hooks.clear()
    hub_client_module.register_dead_end_hook(hook)
    try:
        with _with_transport(_mk_transport(calls, {"token": 401})):
            assert await hub_client.get_m2m_token() is None
            assert await hub_client.get_m2m_token() is None   # cooldown : le hook n'est pas rappelé
            _time_passes(hub_client)
            assert await hub_client.get_m2m_token() is None
    finally:
        hub_client_module._dead_end_hooks.clear()
    assert started == ["started", "started"]


async def test_dead_end_hook_error_does_not_break_client_nor_next_hook(dead_end_client):
    """Chaque hook est isolé : un hook qui lève ne casse ni le client (le
    coupe-circuit s'arme quand même) ni les hooks suivants."""
    calls: list = []
    started: list = []

    async def failing_hook():
        raise RuntimeError("hook cassé")

    async def hook():
        started.append("started")

    hub_client_module._dead_end_hooks.clear()
    hub_client_module.register_dead_end_hook(failing_hook)
    hub_client_module.register_dead_end_hook(hook)
    try:
        with _with_transport(_mk_transport(calls, {"token": 401})):
            assert await hub_client.get_m2m_token() is None
    finally:
        hub_client_module._dead_end_hooks.clear()
    assert started == ["started"]
    assert hub_client._m2m_401_strikes == 1
    assert _cooldown_s(hub_client) == pytest.approx(15, abs=1)


async def test_unregistered_dead_end_hook_is_not_called(dead_end_client):
    started: list = []

    async def hook():
        started.append("started")

    hub_client_module._dead_end_hooks.clear()
    hub_client_module.register_dead_end_hook(hook)
    hub_client_module.unregister_dead_end_hook(hook)
    try:
        with _with_transport(_mk_transport([], {"token": 401})):
            assert await hub_client.get_m2m_token() is None
    finally:
        hub_client_module._dead_end_hooks.clear()
    assert started == []
    hub_client_module.unregister_dead_end_hook(hook)   # double retrait : no-op


async def test_lifespan_dead_end_hook_restarts_reconnection_loop(dead_end_isolation, monkeypatch):
    """Composition réelle, sans hook factice : le lifespan de create_app
    inscrit son hook de relance, l'impasse M2M (jeton 401 puis ré-inscription
    refusée) l'appelle, et la boucle de reconnexion de l'app repart.
    Modèle : app saine au boot (la boucle de boot s'est terminée à son
    premier succès), puis le secret tourne — la boucle doit revenir pour
    relire le fichier partagé toutes les 15 s."""
    from hub_socle import create_app
    runs: list = []
    restarted = asyncio.Event()

    async def fake_loop():
        runs.append("run")
        if len(runs) == 1:
            return                              # boucle de boot : sortie au premier succès
        restarted.set()
        await asyncio.Event().wait()            # relancée : tourne jusqu'à l'annulation

    monkeypatch.setattr(app_module, "hub_reconnection_loop", fake_loop)
    app = create_app()
    hooks = hub_client_module._dead_end_hooks
    hooks_before = list(hooks)
    calls: list = []
    async with app.router.lifespan_context(app):
        boot_task = app.state.hub_reconnect_task
        await asyncio.wait({boot_task}, timeout=1)              # la boucle de boot se termine
        assert boot_task.done()
        with _with_transport(_mk_transport(calls, {"token": 401})):
            assert await hub_client.get_m2m_token() is None      # l'impasse s'arme → hook du lifespan
        task = app.state.hub_reconnect_task
        try:
            assert task is not boot_task, "le hook du lifespan doit relancer la boucle"
            assert not task.done()
            await asyncio.wait_for(restarted.wait(), timeout=1)  # et c'est bien la boucle qui tourne
        finally:
            task.cancel()
            with contextlib.suppress(asyncio.CancelledError):
                await task
    assert runs == ["run", "run"]
    assert list(hooks) == hooks_before


# ---------------------------------------------------------------
# Deux comportements de la spec que le throttle de resync masquait
# (revue finale : mutants survivants). Les assertions portent sur les
# appels réseau, jamais sur la variable interne.
# ---------------------------------------------------------------

async def test_auto_resync_guard_blocks_network_even_inside_resync_throttle(dead_end_client):
    """La garde de `_auto_resync` (aucun réseau pendant le cooldown M2M)
    tient seule. Tant que le throttle de resync de 30 s est actif, il
    masque son absence : ici il est levé, le cooldown M2M reste."""
    calls: list = []
    with _with_transport(_mk_transport(calls, {"token": 401})):
        assert await hub_client.get_m2m_token() is None          # impasse : cooldown M2M posé
        assert hub_client._m2m_cooldown_until is not None
        hub_client._last_resync_attempt = None                  # throttle de resync levé, cooldown M2M conservé
        before = list(calls)
        assert await hub_client._auto_resync() is False
    assert calls == before, "aucun appel réseau pendant le cooldown M2M"


async def test_failed_resync_timestamps_attempt_so_next_try_is_single_mint(dead_end_client):
    """Un resync en échec est horodaté. Le cooldown M2M du palier 1 (15 s)
    expire avant le throttle de resync (30 s) : le cycle suivant est donc
    un mint seul, sans ré-inscription."""
    calls: list = []
    with _with_transport(_mk_transport(calls, {"token": 401})):
        assert await hub_client.get_m2m_token() is None          # impasse
        hub_client._m2m_cooldown_until = None                    # le cooldown M2M expire, pas le throttle de resync
        before = len(calls)
        assert await hub_client.get_m2m_token() is None
    assert [path for path, _ in calls[before:]] == ["/api/auth/token"], "un seul mint, aucun register"


# ---------------------------------------------------------------
# Conclusion unique d'un resync en échec : qu'il vienne du mint ou
# d'un appel applicatif, l'épisode a un seul ERROR — informatif —,
# arme le coupe-circuit une seule fois et relance la boucle (hooks).
# ---------------------------------------------------------------

@pytest.mark.parametrize("site", ["hub_endpoint", "discovered_service"])
async def test_caller_dead_end_logs_informative_error_arms_and_fires_hooks(dead_end_client, monkeypatch, caplog, site):
    """Épisode commencé par un appel applicatif : jeton en cache, appel refusé
    401, ré-inscription 401. Le seul ERROR est la ligne informative (cause +
    délai) ; le coupe-circuit est armé et le hook de relance appelé. Avant :
    « Resync échoué, abandon de l'appel » en ERROR — muet, sans armement ni
    hook — et il consommait l'ERROR unique de l'épisode."""
    caplog.set_level(logging.DEBUG, logger="hub_socle.hub_client")
    _cached_token(hub_client)
    if site == "discovered_service":
        peer = hub_client_module.DiscoveredService(slug="peer", name="Peer", api_url="http://peer:9000")
        monkeypatch.setattr(hub_client, "get_service_by_slug", AsyncMock(return_value=peer))

        async def call():
            return await hub_client.call_discovered_service("peer", "/api/x")
    else:
        async def call():
            return await hub_client.call_hub_endpoint("/api/apps/me/shared", method="PUT")
    fired: list = []

    async def hook():
        fired.append("relance")

    hub_client_module._dead_end_hooks.clear()
    hub_client_module.register_dead_end_hook(hook)
    calls: list = []
    try:
        with _with_transport(_mk_transport(calls, {"token": 200})):
            assert await call() is None
    finally:
        hub_client_module._dead_end_hooks.clear()
    errors = [r.getMessage() for r in caplog.records if r.levelno == logging.ERROR]
    assert len(errors) == 1, "la ligne informative est le seul ERROR de l'épisode"
    assert "Resync échoué" in errors[0] and "401" in errors[0]
    assert "ré-inscription refusée" in errors[0]
    assert "nouvelle tentative dans 15s" in errors[0]
    assert _cooldown_s(hub_client) == pytest.approx(15, abs=1)
    assert hub_client._m2m_401_strikes == 1
    assert fired == ["relance"]
    # L'abandon de l'appel n'est plus l'ERROR de l'épisode : contexte de l'appel, en DEBUG.
    assert [r.levelno for r in caplog.records if "abandon de l'appel" in r.getMessage()] == [logging.DEBUG]


async def test_concurrent_callers_arm_once_and_announce_armed_delay(dead_end_isolation, monkeypatch, caplog):
    """Deux appelants simultanés (leurs mints tenus ensemble, puis la
    ré-inscription du premier tenue pendant que le second se gare sur le
    verrou de resync) : un seul arme. L'ERROR unique annonce le délai
    réellement armé — avant, le second appelant rajoutait un strike :
    15 s annoncés, 30 s armés."""
    monkeypatch.setattr(hub_client_module, "_apply_jitter", lambda seconds: seconds)
    caplog.set_level(logging.DEBUG, logger="hub_socle.hub_client")
    calls: list = []
    mints = {"n": 0}
    both_mints_in_flight = asyncio.Event()
    release_mints = asyncio.Event()
    register_in_flight = asyncio.Event()
    release_register = asyncio.Event()

    async def handler(request: httpx.Request) -> httpx.Response:
        path = str(request.url.path)
        calls.append((path, request.content.decode("utf-8", "replace")))
        if path == "/api/auth/token":
            mints["n"] += 1
            if mints["n"] <= 2:                          # les mints des deux appelants, tenus ensemble
                if mints["n"] == 2:
                    both_mints_in_flight.set()
                await release_mints.wait()
        elif not register_in_flight.is_set():            # première ré-inscription : tenue en vol
            register_in_flight.set()
            await release_register.wait()
        return _reply(request, {"token": 401})

    fired: list = []

    async def hook():
        fired.append("relance")

    hub_client_module._dead_end_hooks.clear()
    hub_client_module.register_dead_end_hook(hook)
    try:
        with _with_transport(httpx.MockTransport(handler)):
            callers = [asyncio.create_task(hub_client.get_m2m_token()) for _ in range(2)]
            try:
                await asyncio.wait_for(both_mints_in_flight.wait(), timeout=1)
                release_mints.set()
                await asyncio.wait_for(register_in_flight.wait(), timeout=1)
                await asyncio.sleep(0)                   # le second appelant se gare sur le verrou de resync
                release_register.set()
                assert await asyncio.wait_for(asyncio.gather(*callers), timeout=1) == [None, None]
            finally:
                for caller in callers:
                    caller.cancel()
    finally:
        hub_client_module._dead_end_hooks.clear()
    assert hub_client._m2m_401_strikes == 1, "un seul appelant arme le coupe-circuit"
    assert fired == ["relance"]
    errors = [r.getMessage() for r in _episode_errors(caplog)]
    assert len(errors) == 1
    announced = int(re.search(r"nouvelle tentative dans (\d+)s", errors[0]).group(1))
    assert announced == round(_cooldown_s(hub_client)) == 15, "le délai annoncé est le délai armé"


async def test_error_cause_reflects_resync_outcome(dead_end_client, caplog):
    """`_auto_resync` rend False pour plusieurs raisons : le message de
    l'épisode dit laquelle — refusée par le Hub (401), ignorée (throttle de
    30 s, aucun appel réseau), impossible (Hub injoignable), échec (autre
    statut). Avant : toujours « ré-inscription refusée par le Hub »."""
    caplog.set_level(logging.DEBUG, logger="hub_socle.hub_client")
    calls: list = []
    state = {"token": 401}
    with _with_transport(_mk_transport(calls, state)):
        assert await hub_client.get_m2m_token() is None                # ré-inscription 401
        _time_passes(hub_client)
        hub_client._last_resync_attempt = datetime.now(timezone.utc)   # dernière tentative il y a moins de 30 s
        assert await hub_client.get_m2m_token() is None                # resync ignoré
        _time_passes(hub_client)
        state["register_unreachable"] = True
        assert await hub_client.get_m2m_token() is None                # Hub injoignable
        _time_passes(hub_client)
        state["register_unreachable"] = False
        state["register"] = 500
        assert await hub_client.get_m2m_token() is None                # statut inattendu
    episodes = _episode_records(caplog)
    assert [r.levelno for r in episodes] == [logging.ERROR, logging.DEBUG, logging.DEBUG, logging.DEBUG]
    assert "ré-inscription refusée par le Hub" in episodes[0].getMessage()
    assert "ré-inscription ignorée" in episodes[1].getMessage()
    assert "ré-inscription impossible" in episodes[2].getMessage()
    assert "ré-inscription en échec" in episodes[3].getMessage()
    assert [path for path, _ in calls].count("/api/apps/register") == 3, "le resync ignoré ne fait aucun appel réseau"


async def test_mint_in_flight_adoption_does_not_arm_phantom_episode(dead_end_client, tmp_path, caplog):
    """Parité Rust — le secret est capturé AVANT le mint. Le fichier corrigé
    est adopté pendant que le mint est en vol : le 401 qui revient concerne
    l'ancien secret. Rien n'est armé (avant : un épisode fantôme, un strike
    sur des identifiants qui venaient d'être remplacés) ; le prochain mint
    part des identifiants adoptés."""
    caplog.set_level(logging.DEBUG, logger="hub_socle.hub_client")
    calls: list = []
    gate = _Gate()                                      # le mint, tenu en vol
    with _with_transport(_mk_gated_transport(calls, {"token": 401}, {"/api/auth/token": gate})):
        assert await _while_held(hub_client.get_m2m_token(), gate,
                                 lambda: _adopt_corrected_file(tmp_path)) is None
    assert calls[0][0] == "/api/auth/token"
    assert calls[0][1].rsplit("client_secret=", 1)[1] == "secret", "le 401 concernait l'ancien secret"
    assert hub_client._m2m_cooldown_until is None
    assert hub_client._m2m_401_strikes == 0
    assert hub_client.is_m2m_unavailable is False
    assert _episode_records(caplog) == []


async def test_announced_delay_is_jittered_delay(dead_end_client, monkeypatch, caplog):
    """Le délai annoncé est le délai réellement armé, gigue comprise : ici
    _apply_jitter double le palier 1 (15 s) — l'ERROR annonce 30 s, et non
    le palier brut."""
    monkeypatch.setattr(hub_client_module, "_apply_jitter", lambda seconds: seconds * 2)
    caplog.set_level(logging.DEBUG, logger="hub_socle.hub_client")
    calls: list = []
    with _with_transport(_mk_transport(calls, {"token": 401})):
        assert await hub_client.get_m2m_token() is None
    errors = [r.getMessage() for r in _episode_errors(caplog)]
    assert len(errors) == 1
    announced = int(re.search(r"nouvelle tentative dans (\d+)s", errors[0]).group(1))
    assert announced == round(_cooldown_s(hub_client)) == 30


@pytest.fixture
def transfert_enabled(monkeypatch):
    """Le module opt-in de transfert activé pour le test (même schéma que
    test_hub_transfert.py)."""
    monkeypatch.setenv("HUB_TRANSFERT_ENABLED", "true")
    get_settings.cache_clear()
    yield
    get_settings.cache_clear()


async def test_hub_transfert_call_concludes_dead_end(dead_end_client, transfert_enabled, tmp_path):
    """Le module de transfert relance lui-même le resync sur un 401 de ses
    appels : l'échec conclut l'impasse comme les autres sites d'appel
    (armement), et l'appel reste en échec explicite."""
    from hub_socle import hub_transfert
    pdf = tmp_path / "doc.pdf"
    pdf.write_bytes(b"%PDF-1.4 x")
    calls: list = []
    with _with_transport(_mk_transport(calls, {"token": 401})), \
            patch.object(hub_transfert, "_resolve", AsyncMock(return_value=("http://hft", "tok"))):
        with pytest.raises(hub_transfert.HubTransfertError) as exc:
            await hub_transfert.upload_file("flux-1", pdf)
    assert exc.value.status == 401
    assert hub_client._m2m_401_strikes == 1
    assert _cooldown_s(hub_client) == pytest.approx(15, abs=1)


@pytest.mark.parametrize("token_source", ["jeton M2M en cache", "jeton utilisateur (piggyback)"])
async def test_caller_401_with_ignored_resync_does_not_arm_m2m_breaker(dead_end_client, caplog, token_source):
    """Un 401 d'appel ne prouve rien sur les identifiants M2M (jeton
    utilisateur en piggyback, ou jeton M2M refusé par un pair) : quand le
    resync est IGNORÉ (moins de 30 s depuis la dernière tentative), il n'y a
    rien à conclure — ni armement, ni ERROR : il n'apprend rien sur les
    identifiants. Seul un resync tenté et refusé conclut (voir
    test_caller_dead_end_logs_informative_error_arms_and_fires_hooks) ; le
    mint reste l'autorité. L'ERROR unique de l'épisode n'est pas consommé."""
    caplog.set_level(logging.DEBUG, logger="hub_socle.hub_client")
    calls: list = []
    state = {"token": 401}
    with _with_transport(_mk_transport(calls, state)):
        hub_client._last_resync_attempt = datetime.now(timezone.utc)    # le resync sera ignoré (throttle 30 s)
        if token_source.startswith("jeton utilisateur"):
            with hub_client_module.user_token_context("jeton-utilisateur-perime"):
                result = await hub_client.call_hub_endpoint("/api/x")
        else:
            _cached_token(hub_client)
            result = await hub_client.call_hub_endpoint("/api/x")
        assert result is None or result.get("status_code") == 401        # l'appel reste en échec
        assert [path for path, _ in calls] == ["/api/x"], "aucun resync réseau : ignoré"
        assert hub_client._m2m_401_strikes == 0, "un 401 d'appel suivi d'un resync ignoré n'arme pas le canal M2M"
        assert hub_client._m2m_cooldown_until is None
        assert hub_client.is_m2m_unavailable is False
        assert _episode_errors(caplog) == []
        # L'ERROR unique de l'épisode est toujours disponible pour la vraie impasse.
        _time_passes(hub_client)
        assert await hub_client.get_m2m_token() is None                  # jeton 401, ré-inscription refusée
    assert len(_episode_errors(caplog)) == 1
