# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""
Tests de la résolution flexible des slugs de services M2M.

En lab, les apps partagent un suffixe d'environnement (ex: "salarie-exemplelab")
alors que le code référence les slugs de prod ("salarie"). Sans résolution,
l'enrichissement salariés et la réconciliation téléphonie sont silencieusement
inopérants en lab.
"""
import os
import tempfile

os.environ.setdefault("UPLOADS_DIR", tempfile.mkdtemp(prefix="test_uploads_"))

import pytest
from unittest.mock import AsyncMock, patch

from hub_socle.hub_client import HubClient


@pytest.fixture
def client():
    return HubClient()


def _patch_discover(client, slugs):
    return patch.object(client, "discover_services", AsyncMock(return_value={s: object() for s in slugs}))


@pytest.mark.asyncio
async def test_resolve_exact_slug(client):
    with _patch_discover(client, ["salarie", "exemple-app"]):
        assert await client.resolve_service_slug("salarie") == "salarie"


@pytest.mark.asyncio
async def test_resolve_suffixed_slug_prefers_own_environment(client):
    """Le slug suffixé correspondant à l'environnement de l'app est préféré."""
    with patch("hub_socle.hub_client.get_settings") as mock_settings, _patch_discover(
        client, ["salarie-exemplelab", "salarie-prod", "exemple-app-exemplelab"]
    ):
        mock_settings.return_value.APP_SLUG = "exemple-app-exemplelab"
        assert await client.resolve_service_slug("salarie") == "salarie-exemplelab"


@pytest.mark.asyncio
async def test_resolve_suffixed_slug_falls_back_to_first_candidate(client):
    with patch("hub_socle.hub_client.get_settings") as mock_settings, _patch_discover(
        client, ["salarie-envX"]
    ):
        mock_settings.return_value.APP_SLUG = "exemple-app"
        assert await client.resolve_service_slug("salarie") == "salarie-envX"


@pytest.mark.asyncio
async def test_resolve_unknown_slug_returns_none(client):
    with _patch_discover(client, ["autre-app"]):
        assert await client.resolve_service_slug("salarie") is None


@pytest.mark.asyncio
async def test_resolve_result_is_cached(client):
    with _patch_discover(client, ["salarie-exemplelab"]) as mock_discover:
        first = await client.resolve_service_slug("salarie")
        second = await client.resolve_service_slug("salarie")
        assert first == second == "salarie-exemplelab"
        assert mock_discover.await_count == 1, "la résolution doit être mise en cache"
