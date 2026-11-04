# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""
FIX AN-5 (banc 2.23.1) : health/detailed doit refléter la découverte LIVE des
services (comme /api/m2m/discover) et non une valeur figée ; en cas d'échec de
l'appel live, fallback sur app.state.discovered_services_count (stocké au
démarrage par la lifespan).
"""
from unittest.mock import AsyncMock

import pytest

import hub_socle.routes.core as core_routes
from hub_socle.hub_client import DiscoveredService, HubCredentials


def _svc(slug: str) -> DiscoveredService:
    return DiscoveredService(slug=slug, name=slug, api_url=f"http://{slug}:8000")


@pytest.fixture
def outbox_stats_mock(monkeypatch):
    """health/detailed lit outbox_service.get_stats() sur la DB globale —
    isolé ici (hors périmètre du test)."""
    mock = AsyncMock(return_value={"total": 0, "pending": 0, "delivered": 0, "failed": 0})
    monkeypatch.setattr(core_routes.outbox_service, "get_stats", mock)
    return mock


@pytest.fixture
def registered_hub(monkeypatch):
    """Rend le hub_client singleton « enregistré » (is_registered → True)."""
    hc = core_routes.hub_client
    monkeypatch.setattr(
        hc, "_credentials", HubCredentials(client_id="sa_x", client_secret="s")
    )
    return hc


class TestHealthDetailedLiveDiscovery:
    @pytest.mark.asyncio
    async def test_discovered_count_reflects_live_value(self, admin_client, registered_hub, monkeypatch, outbox_stats_mock):
        monkeypatch.setattr(
            registered_hub,
            "list_discovered_services",
            AsyncMock(return_value=[_svc("a"), _svc("b"), _svc("c")]),
        )

        response = await admin_client.get("/api/health/detailed")

        assert response.status_code == 200
        body = response.json()
        assert body["services"]["discovered_count"] == 3, (
            "health/detailed doit lire la découverte LIVE, pas un compteur figé"
        )
        assert {s["slug"] for s in body["services"]["services"]} == {"a", "b", "c"}

    @pytest.mark.asyncio
    async def test_fallback_to_startup_state_when_live_fails(self, admin_client, registered_hub, monkeypatch, outbox_stats_mock, app):
        app.state.discovered_services_count = 7

        async def _boom(force_refresh=False):
            raise RuntimeError("hub injoignable")

        monkeypatch.setattr(registered_hub, "list_discovered_services", _boom)

        response = await admin_client.get("/api/health/detailed")

        assert response.status_code == 200, "l'échec de la découverte live ne doit pas casser le health"
        assert response.json()["services"]["discovered_count"] == 7

    @pytest.mark.asyncio
    async def test_zero_when_not_registered(self, admin_client, monkeypatch, outbox_stats_mock):
        """App non enregistrée : pas d'appel live (pas de tentative de register sur un health), count 0."""
        hc = core_routes.hub_client
        monkeypatch.setattr(hc, "_credentials", None)
        live = AsyncMock(return_value=[_svc("ghost")])
        monkeypatch.setattr(hc, "list_discovered_services", live)

        response = await admin_client.get("/api/health/detailed")

        assert response.status_code == 200
        assert response.json()["services"]["discovered_count"] == 0
        live.assert_not_awaited()
