# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""
T2a (self-healing M2M) : _recover_credentials doit passer par le
ré-enregistrement trusted (POST /api/apps/register) et non par
regenerate-secret (voie morte : exige un token M2M valide, or le secret
est précisément ce qu'on a perdu).
"""
import pytest
from unittest.mock import AsyncMock, MagicMock

from hub_socle.hub_client import HubClient


def _register_ok_response():
    response = MagicMock()
    response.status_code = 200
    response.json.return_value = {
        "is_new": False,
        "credentials": {
            "client_id": "sa_test123",
            "client_secret": "secret_test456",
        },
    }
    return response


class TestRecoverCredentialsViaRegister:
    @pytest.mark.asyncio
    async def test_recover_calls_register_not_regenerate(self, tmp_path, monkeypatch):
        hub = HubClient()
        hub._credentials = None

        mock_http = MagicMock()
        mock_http.post = AsyncMock(return_value=_register_ok_response())
        hub._get_client = AsyncMock(return_value=mock_http)

        # Rediriger la persistance vers un tmp_dir isolé
        import hub_socle.hub_client as hub_client
        monkeypatch.setattr(hub_client, "CREDENTIALS_FILE", str(tmp_path / ".hub_credentials"))
        # Lock fichier du resync (flock) isolé également (parité Task 5 :
        # _recover_credentials acquiert le flock .hub_register.lock)
        monkeypatch.setattr(hub_client, "REGISTER_LOCK_FILE", str(tmp_path / ".hub_register.lock"))

        ok = await hub._recover_credentials()

        assert ok is True
        # Un seul appel HTTP, vers register (PAS regenerate-secret)
        mock_http.post.assert_called_once()
        called_url = mock_http.post.call_args[0][0] if mock_http.post.call_args[0] else mock_http.post.call_args.kwargs.get("url", "")
        assert called_url.endswith("/api/apps/register"), f"URL appelée: {called_url}"
        assert "regenerate-secret" not in called_url
        # Credentials mis à jour
        assert hub._credentials.client_id == "sa_test123"
        assert hub._credentials.client_secret == "secret_test456"

    @pytest.mark.asyncio
    async def test_recover_failure_returns_false(self, tmp_path, monkeypatch):
        import hub_socle.hub_client as hub_client
        # Storage hermétique : l'adoption (Task 5) lit le fichier partagé —
        # sans redirection, /tmp/.hub_credentials de la machine serait adopté.
        monkeypatch.setattr(hub_client, "CREDENTIALS_FILE", str(tmp_path / ".hub_credentials"))
        monkeypatch.setattr(hub_client, "REGISTER_LOCK_FILE", str(tmp_path / ".hub_register.lock"))
        hub = HubClient()
        hub._credentials = None

        mock_http = MagicMock()
        err_response = MagicMock()
        err_response.status_code = 500
        err_response.text = "boom"
        mock_http.post = AsyncMock(return_value=err_response)
        hub._get_client = AsyncMock(return_value=mock_http)

        ok = await hub._recover_credentials()
        assert ok is False


class TestRecoverCredentialsLegacyHub:
    """Hub legacy (ex: hub legacy pré-H9, sans rotation T1 au register) : register
    répond 200 avec is_new=False et credentials SANS client_secret.
    _recover_credentials doit alors retenter via /me/regenerate-secret
    (X-Slug, voie self-service legacy whitelistée réseau Docker)."""

    @pytest.mark.asyncio
    async def test_legacy_fallback_regenere_le_secret(self, tmp_path, monkeypatch):
        hub = HubClient()
        hub._credentials = None

        register_resp = MagicMock()
        register_resp.status_code = 200
        register_resp.json.return_value = {
            "is_new": False,
            "credentials": {"client_id": "sa_legacy"},
        }
        regen_resp = MagicMock()
        regen_resp.status_code = 200
        regen_resp.json.return_value = {
            "client_id": "sa_legacy",
            "client_secret": "secret_legacy",
        }
        mock_http = MagicMock()
        mock_http.post = AsyncMock(side_effect=[register_resp, regen_resp])
        hub._get_client = AsyncMock(return_value=mock_http)

        import hub_socle.hub_client as hub_client
        monkeypatch.setattr(hub_client, "CREDENTIALS_FILE", str(tmp_path / ".hub_credentials"))
        monkeypatch.setattr(hub_client, "REGISTER_LOCK_FILE", str(tmp_path / ".hub_register.lock"))

        ok = await hub._recover_credentials()

        assert ok is True
        assert mock_http.post.await_count == 2
        first_call, second_call = mock_http.post.await_args_list[0], mock_http.post.await_args_list[1]
        assert first_call.args[0].endswith("/api/apps/register")
        assert second_call.args[0].endswith("/api/apps/me/regenerate-secret")
        assert second_call.kwargs["headers"]["X-Slug"] == hub.settings.APP_SLUG
        assert hub._credentials.client_id == "sa_legacy"
        assert hub._credentials.client_secret == "secret_legacy"

    @pytest.mark.asyncio
    async def test_legacy_fallback_echec_retourne_false(self, tmp_path, monkeypatch):
        hub = HubClient()
        hub._credentials = None

        register_resp = MagicMock()
        register_resp.status_code = 200
        register_resp.json.return_value = {
            "is_new": False,
            "credentials": {"client_id": "sa_legacy"},
        }
        regen_resp = MagicMock()
        regen_resp.status_code = 401
        regen_resp.text = "Token M2M requis"
        mock_http = MagicMock()
        mock_http.post = AsyncMock(side_effect=[register_resp, regen_resp])
        hub._get_client = AsyncMock(return_value=mock_http)

        import hub_socle.hub_client as hub_client
        monkeypatch.setattr(hub_client, "CREDENTIALS_FILE", str(tmp_path / ".hub_credentials"))
        monkeypatch.setattr(hub_client, "REGISTER_LOCK_FILE", str(tmp_path / ".hub_register.lock"))

        ok = await hub._recover_credentials()
        assert ok is False
