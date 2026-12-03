# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

from pathlib import Path
from unittest.mock import AsyncMock, patch

import logging

import pytest

from hub_socle.hub_client import HubClient, HubCredentials


def test_load_depends_yaml_returns_empty_when_absent(tmp_path):
    client = HubClient()
    with patch("hub_socle.hub_client.DEPENDS_BACKEND_FILE", tmp_path / "nonexistent.yaml"), patch(
        "hub_socle.hub_client.DEPENDS_ROOT_FILE", tmp_path / "nonexistent-root.yaml"
    ):
        assert client._load_depends_yaml() == []


def test_load_depends_yaml_reads_entries(tmp_path):
    f = tmp_path / "depends.yaml"
    f.write_text(
        "depends_on:\n"
        "  - slug: APP_EXEMPLE\n"
        "    note: Catalogue\n"
        "  - slug: APP_EXEMPLE_E\n"
    )
    client = HubClient()
    with patch("hub_socle.hub_client.DEPENDS_BACKEND_FILE", f), patch(
        "hub_socle.hub_client.DEPENDS_ROOT_FILE", Path("/nonexistent/depends.yaml")
    ):
        result = client._load_depends_yaml()
    assert result == [
        {"slug": "APP_EXEMPLE", "note": "Catalogue"},
        {"slug": "APP_EXEMPLE_E"},
    ]


def test_load_depends_yaml_returns_empty_when_no_depends_on_key(tmp_path):
    f = tmp_path / "depends.yaml"
    f.write_text("# just a comment\n")
    client = HubClient()
    with patch("hub_socle.hub_client.DEPENDS_BACKEND_FILE", f), patch(
        "hub_socle.hub_client.DEPENDS_ROOT_FILE", Path("/nonexistent/depends.yaml")
    ):
        assert client._load_depends_yaml() == []


def test_load_depends_yaml_returns_empty_on_corrupted_yaml(tmp_path):
    f = tmp_path / "depends.yaml"
    f.write_text("depends_on: [[unclosed")
    client = HubClient()
    with patch("hub_socle.hub_client.DEPENDS_BACKEND_FILE", f), patch(
        "hub_socle.hub_client.DEPENDS_ROOT_FILE", Path("/nonexistent/depends.yaml")
    ):
        assert client._load_depends_yaml() == []


async def _async_true():
    return True


@pytest.mark.asyncio
async def test_register_sends_dependencies_to_hub(monkeypatch, tmp_path):
    """register() réussit puis envoie le depends.yaml au hub via call_hub_endpoint."""
    f = tmp_path / "depends.yaml"
    f.write_text("depends_on:\n  - slug: APP_EXEMPLE\n")

    client = HubClient()
    with patch("hub_socle.hub_client.DEPENDS_BACKEND_FILE", f), patch(
        "hub_socle.hub_client.DEPENDS_ROOT_FILE", Path("/nonexistent/depends.yaml")
    ):
        monkeypatch.setattr(client, "_do_register", lambda: _async_true())
        monkeypatch.setattr(client, "_load_credentials_from_file", lambda: False)

        calls = []
        async def fake_call(endpoint, method="GET", **kwargs):
            calls.append((endpoint, method, kwargs))
            return {"status_code": 200}
        monkeypatch.setattr(client, "call_hub_endpoint", fake_call)

        result = await client.register()
        assert result is True

    dep_calls = [c for c in calls if c[0] == "/api/apps/dependencies"]
    assert len(dep_calls) == 1
    assert dep_calls[0][1] == "POST"
    assert dep_calls[0][2]["json"] == {"depends_on": [{"slug": "APP_EXEMPLE"}]}


@pytest.mark.asyncio
async def test_register_does_not_crash_if_depends_send_fails(monkeypatch, tmp_path):
    """Si l'envoi échoue, register() a quand même réussi (non bloquant)."""
    f = tmp_path / "depends.yaml"
    f.write_text("depends_on:\n  - slug: APP_EXEMPLE\n")

    client = HubClient()
    with patch("hub_socle.hub_client.DEPENDS_BACKEND_FILE", f), patch(
        "hub_socle.hub_client.DEPENDS_ROOT_FILE", Path("/nonexistent/depends.yaml")
    ):
        monkeypatch.setattr(client, "_do_register", lambda: _async_true())
        monkeypatch.setattr(client, "_load_credentials_from_file", lambda: False)

        async def failing_call(endpoint, method="GET", **kwargs):
            raise Exception("network down")
        monkeypatch.setattr(client, "call_hub_endpoint", failing_call)

        result = await client.register()
        assert result is True


@pytest.mark.asyncio
async def test_register_sends_deps_even_with_cached_credentials(monkeypatch, tmp_path):
    f = tmp_path / "depends.yaml"
    f.write_text("depends_on:\n  - slug: APP_EXEMPLE\n  - slug: APP_EXEMPLE_E\n")

    client = HubClient()
    with patch("hub_socle.hub_client.DEPENDS_BACKEND_FILE", f), patch(
        "hub_socle.hub_client.DEPENDS_ROOT_FILE", Path("/nonexistent/depends.yaml")
    ):
        # Credentials en cache avec la version COURANTE → chemin « sync simple »
        # (un fichier dont la version diffère déclenche désormais un register complet).
        from hub_socle.config import APP_VERSION as _app_version

        def _fake_load_credentials():
            client._credentials = HubCredentials(
                client_id="sa_cached",
                client_secret="secret_cached",
                version=_app_version,
            )
            return True

        monkeypatch.setattr(client, "_load_credentials_from_file", _fake_load_credentials)

        calls = []
        async def fake_call(endpoint, method="GET", **kwargs):
            calls.append((endpoint, method, kwargs))
            return {"status_code": 200}
        monkeypatch.setattr(client, "call_hub_endpoint", fake_call)

        result = await client.register()
        assert result is True

    dep_calls = [c for c in calls if c[0] == "/api/apps/dependencies"]
    assert len(dep_calls) == 1
    assert dep_calls[0][2]["json"]["depends_on"] == [
        {"slug": "APP_EXEMPLE"},
        {"slug": "APP_EXEMPLE_E"},
    ]


def _records(caplog, level: int, needle: str) -> list:
    """Records du logger hub_client, au niveau `level`, contenant `needle`."""
    return [r for r in caplog.records
            if r.name == "hub_socle.hub_client"
            and r.levelno == level and needle in r.getMessage()]


@pytest.mark.asyncio
async def test_push_deps_does_not_log_success_when_call_fails(monkeypatch, caplog):
    """call_hub_endpoint renvoie None (mint refusé, réseau en erreur) : pas de
    ligne « Dépendances envoyées » — un WARNING à la place."""
    client = HubClient()
    monkeypatch.setattr(client, "_load_depends_yaml", lambda: [{"slug": "x", "note": "n"}])
    monkeypatch.setattr(client, "call_hub_endpoint", AsyncMock(return_value=None))

    with caplog.at_level(logging.INFO, logger="hub_socle.hub_client"):
        await client._push_deps_to_hub()

    assert _records(caplog, logging.INFO, "Dépendances envoyées") == [], (
        "aucun succès ne doit être loggé quand l'envoi échoue")
    assert len(_records(caplog, logging.WARNING, "épendances")) == 1


@pytest.mark.asyncio
async def test_push_deps_logs_success_when_call_succeeds(monkeypatch, caplog):
    client = HubClient()
    monkeypatch.setattr(client, "_load_depends_yaml", lambda: [{"slug": "x", "note": "n"}])
    monkeypatch.setattr(client, "call_hub_endpoint", AsyncMock(return_value={"dependencies": 1}))

    with caplog.at_level(logging.INFO, logger="hub_socle.hub_client"):
        await client._push_deps_to_hub()

    assert len(_records(caplog, logging.INFO, "Dépendances envoyées")) == 1


@pytest.mark.asyncio
async def test_report_sync_calls_endpoint(monkeypatch):
    client = HubClient()
    calls = []
    async def fake_call(endpoint, method="GET", **kwargs):
        calls.append((endpoint, method, kwargs))
        return {"status_code": 200}
    monkeypatch.setattr(client, "call_hub_endpoint", fake_call)

    await client.report_sync("APP_EXEMPLE")

    assert len(calls) == 1
    assert calls[0][0] == "/api/apps/sync-report"
    assert calls[0][1] == "POST"
    assert calls[0][2]["json"] == {"target": "APP_EXEMPLE"}


@pytest.mark.asyncio
async def test_do_register_sends_cached_m2m_bearer(monkeypatch):
    """Une réinscription avec token cache transmet une preuve au Hub."""
    client = HubClient()
    client._credentials = HubCredentials(
        client_id="client-id",
        client_secret="client-secret",
        access_token="cached-m2m-token",
    )
    sent = {}

    class Response:
        status_code = 200
        def json(self):
            return {"credentials": {"client_id": "client-id", "client_secret": "new-secret"}, "is_new": False}

    class FakeHttpClient:
        async def post(self, url, **kwargs):
            sent.update(kwargs)
            return Response()

    async def fake_get_client():
        return FakeHttpClient()

    monkeypatch.setattr(client, "_get_client", fake_get_client)
    monkeypatch.setattr(client, "_save_credentials_to_file", lambda: None)

    assert await client._do_register() is True
    # Marqueur idempotent toujours présent (contrat Task 5) + preuve Bearer.
    assert sent["headers"] == {
        "X-Hub-Register-Idempotent": "1",
        "Authorization": "Bearer cached-m2m-token",
    }


@pytest.mark.asyncio
async def test_do_register_bootstrap_has_no_bearer(monkeypatch):
    """Le premier bootstrap sans credentials ne doit pas tenter de token M2M."""
    client = HubClient()
    sent = {}

    class Response:
        status_code = 200
        def json(self):
            return {"credentials": {"client_id": "client-id", "client_secret": "new-secret"}, "is_new": True}

    class FakeHttpClient:
        async def post(self, url, **kwargs):
            sent.update(kwargs)
            return Response()

    async def fake_get_client():
        return FakeHttpClient()

    monkeypatch.setattr(client, "_get_client", fake_get_client)
    monkeypatch.setattr(client, "_save_credentials_to_file", lambda: None)

    assert await client._do_register() is True
    # Bootstrap sans credentials : PAS de Bearer, mais le marqueur idempotent
    # part sur CHAQUE register (contrat Task 5).
    assert sent["headers"] == {"X-Hub-Register-Idempotent": "1"}


@pytest.mark.asyncio
async def test_report_sync_swallows_exceptions(monkeypatch):
    """report_sync ne lève jamais (best-effort)."""
    client = HubClient()
    async def failing_call(endpoint, method="GET", **kwargs):
        raise Exception("network down")
    monkeypatch.setattr(client, "call_hub_endpoint", failing_call)

    # Ne doit pas lever
    await client.report_sync("APP_EXEMPLE")
