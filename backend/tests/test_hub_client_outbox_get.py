# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""Outbox : les GET ne partent JAMAIS en file (incident 09/11/2026).

L'outbox rejoue url + method + payload mais PAS les query params : un GET
en file est rejoué incomplet (ex. m2m/sync sans `since` → 422 en boucle,
dead letter après 10 essais, 10 erreurs dans l'audit du hub à chaque fois).
Une lecture perdue (5xx / erreur réseau) est refaite au prochain cycle
applicatif — seule une écriture justifie la garantie outbox.
"""
import httpx
from unittest.mock import AsyncMock, patch

import hub_socle.hub_client as hub_client_module
from hub_socle.hub_client import hub_client


def _fake_service():
    svc = AsyncMock()
    svc.api_url = "http://peer:9000"
    return svc


def _response(status=200, content=b'{"ok": true}', request_method="GET"):
    return httpx.Response(status, content=content,
                          request=httpx.Request(request_method, "http://peer/x"))


class TestDiscoveredServiceGetNoOutbox:
    async def test_json_get_5xx_no_outbox(self):
        enq = AsyncMock()
        with patch.object(hub_client, "get_service_by_slug",
                          AsyncMock(return_value=_fake_service())), \
             patch.object(hub_client, "get_m2m_token",
                          AsyncMock(return_value="tok")), \
             patch.object(hub_client, "_get_client",
                          AsyncMock(return_value=httpx.AsyncClient(
                              transport=httpx.MockTransport(
                                  lambda r: _response(500, b"boom"))))), \
             patch.object(hub_client_module.outbox_service, "enqueue", enq):
            result = await hub_client.call_discovered_service(
                "peer", "/api/messages/m2m/sync", method="GET",
                params={"since": "2026-11-09T00:00:00"})
        assert isinstance(result, dict) and "error" in (result or {})
        enq.assert_not_called()

    async def test_json_get_request_error_no_outbox(self):
        enq = AsyncMock()

        def handler(request):
            raise httpx.ConnectError("hub indisponible", request=request)

        with patch.object(hub_client, "get_service_by_slug",
                          AsyncMock(return_value=_fake_service())), \
             patch.object(hub_client, "get_m2m_token",
                          AsyncMock(return_value="tok")), \
             patch.object(hub_client, "_get_client",
                          AsyncMock(return_value=httpx.AsyncClient(
                              transport=httpx.MockTransport(handler)))), \
             patch.object(hub_client_module.outbox_service, "enqueue", enq):
            result = await hub_client.call_discovered_service(
                "peer", "/api/messages/m2m/sync", method="GET",
                params={"since": "2026-11-09T00:00:00"})
        assert result is None
        enq.assert_not_called()

    async def test_json_post_5xx_still_outbox(self):
        """Invariant : seules les écritures gardent la garantie outbox."""
        enq = AsyncMock()
        enq.return_value = 1
        with patch.object(hub_client, "get_service_by_slug",
                          AsyncMock(return_value=_fake_service())), \
             patch.object(hub_client, "get_m2m_token",
                          AsyncMock(return_value="tok")), \
             patch.object(hub_client, "_get_client",
                          AsyncMock(return_value=httpx.AsyncClient(
                              transport=httpx.MockTransport(
                                  lambda r: _response(503, b"down",
                                                      request_method="POST"))))), \
             patch.object(hub_client_module.outbox_service, "enqueue", enq):
            await hub_client.call_discovered_service(
                "peer", "/api/orders", method="POST", json={"a": 1})
        enq.assert_awaited_once()


class TestHubEndpointGetNoOutbox:
    async def test_json_get_request_error_no_outbox(self):
        enq = AsyncMock()

        def handler(request):
            raise httpx.ConnectError("hub redémarre", request=request)

        with patch.object(hub_client, "get_m2m_token",
                          AsyncMock(return_value="tok")), \
             patch.object(hub_client, "_get_client",
                          AsyncMock(return_value=httpx.AsyncClient(
                              transport=httpx.MockTransport(handler)))), \
             patch.object(hub_client_module.outbox_service, "enqueue", enq):
            result = await hub_client.call_hub_endpoint(
                "/api/messages/m2m/sync", method="GET",
                params={"since": "2026-11-09T00:00:00"})
        assert result is None
        enq.assert_not_called()

    async def test_json_get_5xx_no_outbox(self):
        enq = AsyncMock()
        with patch.object(hub_client, "get_m2m_token",
                          AsyncMock(return_value="tok")), \
             patch.object(hub_client, "_get_client",
                          AsyncMock(return_value=httpx.AsyncClient(
                              transport=httpx.MockTransport(
                                  lambda r: _response(500, b"boom"))))), \
             patch.object(hub_client_module.outbox_service, "enqueue", enq):
            result = await hub_client.call_hub_endpoint(
                "/api/messages/m2m/sync", method="GET",
                params={"since": "2026-11-09T00:00:00"})
        assert isinstance(result, dict) and "error" in (result or {})
        enq.assert_not_called()
