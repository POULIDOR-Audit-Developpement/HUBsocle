# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""Santé véridique : `hub_connected` ne doit pas être un faux vert quand le
mint M2M est refusé (403 « Service account désactivé », app pending sur Hub
strict — labo 03/12/2026).

`app.state.is_registered`, figé au boot par la lifespan, disait « connecté »
alors que le canal M2M était indisponible. `HubClient.is_m2m_unavailable`
(posé sur mint refusé 403/401, levé au mint 200 — cf.
test_hub_client_403_cooldown.py) corrige `/api/health` et
`/api/health/detailed`.
"""
from unittest.mock import AsyncMock

import pytest

import hub_socle.routes.core as core_routes
from hub_socle.hub_client import HubCredentials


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


async def test_health_reports_disconnected_while_m2m_unavailable(admin_client, app, registered_hub, outbox_stats_mock, monkeypatch):
    monkeypatch.setattr(app.state, "is_registered", True, raising=False)
    monkeypatch.setattr(registered_hub, "_m2m_unavailable", True, raising=False)
    monkeypatch.setattr(registered_hub, "list_discovered_services", AsyncMock(return_value=[]))
    simple = (await admin_client.get("/api/health")).json()
    assert simple["hub_connected"] is False, "mint M2M refusé → hub_connected faux (faux vert Hub strict)"
    detailed = (await admin_client.get("/api/health/detailed")).json()
    assert detailed["hub"]["connected"] is False
    assert detailed["status"] == "degraded"

async def test_health_reports_connected_when_m2m_available(admin_client, app, registered_hub, outbox_stats_mock, monkeypatch):
    monkeypatch.setattr(app.state, "is_registered", True, raising=False)
    monkeypatch.setattr(registered_hub, "_m2m_unavailable", False, raising=False)
    monkeypatch.setattr(registered_hub, "list_discovered_services", AsyncMock(return_value=[]))
    assert (await admin_client.get("/api/health")).json()["hub_connected"] is True
    detailed = (await admin_client.get("/api/health/detailed")).json()
    assert detailed["hub"]["connected"] is True and detailed["status"] == "healthy"
