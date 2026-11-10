# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""403 persistant au mint M2M : cooldown long entre cycles applicatifs.

Incident 09-10/11/2026 : atelier non approuvé → SA désactivé → chaque
get_m2m_token() faisait 3 réinscriptions + 4 mints (403 systématique),
et le cycle applicatif suivant (sync ~2 min) repartait de zéro — aucun
état entre les invocations. Résultat côté hub : 2019 réinscriptions
legacy + 2523×403 + 257×429 en 2h35.

Le fix : après MAX_RESYNC_ATTEMPTS échecs 403, poser un COOLDOWN
persistant entre cycles (backoff exponentiel sur les « strikes », plafonné)
pendant lequel get_m2m_token() renvoie None SANS aucun appel réseau. Le
cooldown est levé au premier mint 200 (rétablissement — ex. approuvé
entre-temps).
"""
import pytest
import httpx
from unittest.mock import AsyncMock, patch

import hub_socle.hub_client as hub_client_module
from hub_socle.hub_client import hub_client, HubCredentials


def _mk_transport(calls: list):
    """403 systématique sur /api/auth/token, register legacy toujours 200
    (comme le hub en mode compat pendant l'incident)."""
    def handler(request: httpx.Request) -> httpx.Response:
        calls.append(str(request.url.path))
        if request.url.path == "/api/auth/token":
            return httpx.Response(
                403, content=b'{"detail": "Service account d\u00e9sactiv\u00e9"}',
                request=request)
        return httpx.Response(
            200,
            content=(b'{"credentials": {"client_id": "sa_x", '
                     b'"client_secret": "s"}, "is_new": true}'),
            request=request,
        )
    return httpx.MockTransport(handler)


@pytest.fixture
async def fresh_client(monkeypatch):
    """Client socle avec credentials posées (token absent), counters nets,
    backoffs neutralisés (on teste la logique, pas les temps réels)."""
    saved = (hub_client._credentials, getattr(hub_client, "_m2m_cooldown_until", None),
             getattr(hub_client, "_m2m_403_strikes", 0))
    hub_client._m2m_cooldown_until = None
    hub_client._m2m_403_strikes = 0
    hub_client._credentials = HubCredentials(
        client_id="sa_incident", client_secret="secret", version="test")
    monkeypatch.setattr(hub_client_module.asyncio, "sleep",
                        AsyncMock(return_value=None))
    yield hub_client
    (hub_client._credentials, hub_client._m2m_cooldown_until,
     hub_client._m2m_403_strikes) = saved


def _with_transport(transport):
    client = httpx.AsyncClient(transport=transport)
    return patch.object(hub_client, "_get_client", AsyncMock(return_value=client))


@pytest.mark.asyncio
@pytest.mark.timeout(30)
async def test_403_series_then_cooldown_blocks_network(fresh_client):
    """1re série : resync(s) + mints puis None. Le cycle applicatif suivant
    DANS le cooldown : None sans AUCUN appel réseau."""
    calls: list = []
    with _with_transport(_mk_transport(calls)):
        token1 = await hub_client.get_m2m_token()
        assert token1 is None
        registers_first_cycle = calls.count("/api/apps/register")
        assert registers_first_cycle >= 1, "le resync doit avoir tenté un register"
        tokens_first_cycle = calls.count("/api/auth/token")

        # Cycle applicatif suivant (ex. sync toutes les 2 min) :
        assert await hub_client.get_m2m_token() is None

        # AVANT fix : ce cycle refaisait register×3 + mint×4.
        # APRÈS fix : plus aucun appel réseau après la 1ʳᵉ série (cooldown).
        total_registers = calls.count("/api/apps/register")
        assert total_registers == registers_first_cycle, (
            f"aucun register supplémentaire pendant le cooldown "
            f"(1re série: {registers_first_cycle}, total: {total_registers})")
        total_tokens = calls.count("/api/auth/token")
        assert total_tokens == tokens_first_cycle, (
            f"aucun mint supplémentaire pendant le cooldown "
            f"(1re série: {tokens_first_cycle}, total: {total_tokens})")


@pytest.mark.asyncio
@pytest.mark.timeout(30)
async def test_cooldown_released_after_success(fresh_client):
    """Rétablissement (app approuvée entre-temps) : le premier mint 200
    lève le cooldown et rend un token — état nominal retrouvé."""
    calls: list = []
    state = {"down": True}

    def handler(request: httpx.Request) -> httpx.Response:
        calls.append(str(request.url.path))
        if request.url.path == "/api/auth/token":
            if state["down"]:
                return httpx.Response(403, content=b'{"detail": "x"}', request=request)
            return httpx.Response(
                200,
                content=(b'{"access_token": "tok.ok", '
                         b'"expires_at": "2099-01-01T00:00:00Z"}'),
                request=request)
        return httpx.Response(
            200,
            content=(b'{"credentials": {"client_id": "sa_x", '
                     b'"client_secret": "s"}, "is_new": true}'),
            request=request)

    with _with_transport(httpx.MockTransport(handler)):
        # 1ʳᵉ série en échec → cooldown posé
        assert await hub_client.get_m2m_token() is None
        assert fresh_client._m2m_cooldown_until is not None, \
            "le cooldown doit être posé après la série 403"

        # Rétablissement côté hub : l'app vient d'être approuvée — on saute
        # le cooldown (le temps passe) et on bascule le hub en 200.
        fresh_client._m2m_cooldown_until = None
        state["down"] = False
        token = await hub_client.get_m2m_token()
        assert token == "tok.ok"
        assert fresh_client._m2m_cooldown_until is None, \
            "un mint 200 doit lever le cooldown et remettre les strikes à zéro"
        assert fresh_client._m2m_403_strikes == 0
