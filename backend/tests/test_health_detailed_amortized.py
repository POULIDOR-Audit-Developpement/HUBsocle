# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""
Verrouille l'amortissement des appels live de /api/health/detailed.

Le Header socle poll /api/health/detailed toutes les 60 s par onglet ouvert
(refetchInterval 60000). Chaque poll ne doit PAS déclencher un appel live de
découverte services ni un mint M2M : le cache découverte
(DISCOVERED_SERVICES_CACHE_TTL = 60 s dans hub_client.discover_services)
absorbe les polls rapprochés.

Le HTTP sortant est mocké (httpx.MockTransport) : la logique RÉELLE de
hub_client (cache découverte + cache token M2M) s'exécute — on verrouille
le comportement, pas des mocks.
"""
from datetime import datetime, timedelta, timezone
from unittest.mock import AsyncMock, patch

import httpx
import pytest

import hub_socle.routes.core as core_routes
from hub_socle.hub_client import DiscoveredService, HubCredentials, hub_client


def _mk_transport(calls: list) -> httpx.MockTransport:
    """Transport HTTP mocké : mint M2M et découverte services répondent 200.

    Enregistre chaque chemin appelé dans `calls` pour compter les appels live.
    """
    def handler(request: httpx.Request) -> httpx.Response:
        calls.append(str(request.url.path))
        if request.url.path == "/api/auth/token":
            return httpx.Response(
                200, content=b'{"access_token": "tok_test"}', request=request)
        if request.url.path == "/api/apps/discover":
            payload = (
                '[{"slug": "svc-a", "name": "Service A", "api_url": "http://svc-a:8000"},'
                ' {"slug": "svc-b", "name": "Service B", "api_url": "http://svc-b:8000"}]'
            )
            return httpx.Response(200, content=payload.encode(), request=request)
        return httpx.Response(404, content=b'{}', request=request)

    return httpx.MockTransport(handler)


def _with_transport(calls: list):
    client = httpx.AsyncClient(transport=_mk_transport(calls))
    return patch.object(hub_client, "_get_client", AsyncMock(return_value=client))


@pytest.fixture
def outbox_stats_mock(monkeypatch):
    """health/detailed lit outbox_service.get_stats() sur la DB globale —
    isolé ici (hors périmètre du test)."""
    mock = AsyncMock(return_value={"total": 0, "pending": 0, "delivered": 0, "failed": 0})
    monkeypatch.setattr(core_routes.outbox_service, "get_stats", mock)
    return mock


@pytest.fixture
def registered_hub(monkeypatch):
    """Rend le hub_client singleton « enregistré » (is_registered → True),
    credentials fraîches (aucun token M2M hérité d'un test précédent)."""
    hc = core_routes.hub_client
    monkeypatch.setattr(
        hc, "_credentials", HubCredentials(client_id="sa_x", client_secret="s")
    )
    return hc


@pytest.fixture
def clean_discovery_cache(monkeypatch):
    """Isole l'état du cache découverte du singleton (partagé entre les tests)."""
    hc = core_routes.hub_client
    monkeypatch.setattr(hc, "_discovered_services_fetched_at", None)
    monkeypatch.setattr(hc, "_discovered_services", {})
    return hc


class TestHealthDetailedAmortizedLiveCalls:
    @pytest.mark.asyncio
    async def test_three_polls_single_live_discovery(
        self, admin_client, registered_hub, clean_discovery_cache, outbox_stats_mock
    ):
        """3 polls successifs (< 60 s) → UNE SEULE découverte live et ≤ 1 mint
        M2M : le cache 60 s sert les polls suivants (comportement Header 60 s)."""
        calls: list = []
        with _with_transport(calls):
            r1 = await admin_client.get("/api/health/detailed")
            r2 = await admin_client.get("/api/health/detailed")
            r3 = await admin_client.get("/api/health/detailed")

        assert r1.status_code == 200
        assert r2.status_code == 200
        assert r3.status_code == 200

        discover_calls = calls.count("/api/apps/discover")
        assert discover_calls == 1, (
            "3 polls rapprochés doivent partager UNE SEULE découverte live "
            f"(cache 60 s), appels live observés: {discover_calls}"
        )
        token_calls = calls.count("/api/auth/token")
        assert token_calls <= 1, (
            "get_m2m_token ne doit mint qu'au plus une fois pour 3 polls "
            f"(mints observés: {token_calls})"
        )

        # Les 3 réponses servent les données de la découverte live unique.
        for response in (r1, r2, r3):
            body = response.json()
            assert body["services"]["discovered_count"] == 2
            assert {s["slug"] for s in body["services"]["services"]} == {"svc-a", "svc-b"}

    @pytest.mark.asyncio
    async def test_expired_cache_triggers_new_live_call(
        self, admin_client, registered_hub, clean_discovery_cache, outbox_stats_mock, monkeypatch
    ):
        """Cache expiré (_discovered_services_fetched_at = now - 120 s > TTL 60 s) :
        le poll suivant refait UN appel live, remplace les données périmées et
        rafraîchit services.cache_age_seconds (≈ 0, juste re-pris)."""
        hc = core_routes.hub_client
        # Cache périmé avec des données obsolètes : seule une découverte live
        # peut les remplacer par les 2 services fraîchement « découverts ».
        expired_at = datetime.now(timezone.utc) - timedelta(seconds=120)
        monkeypatch.setattr(hc, "_discovered_services_fetched_at", expired_at)
        monkeypatch.setattr(hc, "_discovered_services", {
            "stale": DiscoveredService(slug="stale", name="stale", api_url="http://stale:8000"),
        })

        calls: list = []
        with _with_transport(calls):
            response = await admin_client.get("/api/health/detailed")

        assert response.status_code == 200
        assert calls.count("/api/apps/discover") == 1, (
            "cache expiré (> 60 s) : exactement UN nouvel appel live de découverte "
            f"attendu, observé: {calls.count('/api/apps/discover')}"
        )

        body = response.json()
        assert body["services"]["discovered_count"] == 2, (
            "les données périmées (stale) doivent être remplacées par la découverte live"
        )
        cache_age = body["services"]["cache_age_seconds"]
        assert cache_age is not None
        assert abs(cache_age) < 5, (
            f"cache_age_seconds doit refléter un cache fraîchement rafraîchi (≈ 0), "
            f"observé: {cache_age}"
        )
