# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""
Tests du piggyback utilisateur dans `call_hub_endpoint` (porté d'exemple-app).

Contrat de précédence : token explicite `_auth_token` > ContextVar
`HUB_USER_TOKEN` (piggyback, identité utilisateur) > token M2M (service
account). Une action utilisateur ne doit JAMAIS partir en SA à l'insu,
et une action service ne doit jamais usurper un utilisateur.

Piège §8 respecté : l'instance réelle `hub_client` est mutée via
`patch.object` (les modules qui l'importent gardent la référence instance).
"""
from unittest.mock import AsyncMock, MagicMock, patch

from hub_socle.hub_client import HUB_USER_TOKEN, hub_client, user_token_context


def _client_capture() -> AsyncMock:
    """Client httpx mocké qui capture la requête et répond 200 JSON."""
    resp = MagicMock()
    resp.status_code = 200
    resp.json.return_value = {"ok": True}
    http = AsyncMock()
    http.request = AsyncMock(return_value=resp)
    return http


def _sent_bearer(http: AsyncMock) -> str:
    return http.request.call_args.kwargs["headers"]["Authorization"]


async def test_piggyback_explicit_token_wins():
    """`_auth_token` explicite > ContextVar > M2M."""
    http = _client_capture()
    with patch.object(hub_client, "_get_client", AsyncMock(return_value=http)), \
         patch.object(hub_client, "get_m2m_token", AsyncMock(return_value="m2m-tok")) as m2m:
        with user_token_context("ctx-tok"):
            result = await hub_client.call_hub_endpoint("/api/x", _auth_token="explicit-tok")

    assert result == {"ok": True}
    assert _sent_bearer(http) == "Bearer explicit-tok"
    m2m.assert_not_awaited()


async def test_piggyback_contextvar_used_without_explicit_token():
    """ContextVar positionnée → Bearer utilisateur, M2M non consulté."""
    http = _client_capture()
    with patch.object(hub_client, "_get_client", AsyncMock(return_value=http)), \
         patch.object(hub_client, "get_m2m_token", AsyncMock(return_value="m2m-tok")) as m2m:
        with user_token_context("ctx-tok"):
            await hub_client.call_hub_endpoint("/api/x")

    assert _sent_bearer(http) == "Bearer ctx-tok"
    m2m.assert_not_awaited()
    # La ContextVar ne fuit pas hors du bloc.
    assert HUB_USER_TOKEN.get() is None


async def test_piggyback_absent_falls_back_to_m2m():
    """Ni explicite ni ContextVar → token M2M (comportement historique)."""
    http = _client_capture()
    with patch.object(hub_client, "_get_client", AsyncMock(return_value=http)), \
         patch.object(hub_client, "get_m2m_token", AsyncMock(return_value="m2m-tok")) as m2m:
        await hub_client.call_hub_endpoint("/api/x")

    assert _sent_bearer(http) == "Bearer m2m-tok"
    m2m.assert_awaited_once()
