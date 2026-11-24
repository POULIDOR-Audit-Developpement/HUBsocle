# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""
Register authentifié (mode enforced) : _do_register et _recover_credentials
doivent minter un token SA (client_credentials) AVANT le POST
/api/apps/register dès que des credentials locaux existent, et attacher
Authorization: Bearer. C'est la seule voie par laquelle le Hub bascule
m2m_enforcement_mode de « compat » vers « enforced » (sinon audit
legacy_reregistration et app coincée en mode legacy).

Fallback : sans credentials (première inscription) ou si le mint échoue
(secret invalide, Hub injoignable), le register part SANS header —
toléré tant que l'app est en compat.
"""
import pytest
from datetime import datetime, timedelta, timezone
from unittest.mock import AsyncMock, MagicMock

from hub_socle.hub_client import HubClient


def _token_response():
    response = MagicMock()
    response.status_code = 200
    response.json.return_value = {"access_token": "tok_abc123"}
    return response


def _register_ok_response():
    response = MagicMock()
    response.status_code = 200
    response.json.return_value = {
        "is_new": True,
        "credentials": {
            "client_id": "sa_new123",
            "client_secret": "secret_new456",
        },
    }
    return response


def _register_call(mock_http):
    """Retourne l'appel POST fait vers /api/apps/register (dernier appel)."""
    calls = mock_http.post.await_args_list
    for call in calls:
        url = call.args[0] if call.args else call.kwargs.get("url", "")
        if url.endswith("/api/apps/register"):
            return call
    return None


class TestDoRegisterWithToken:
    @pytest.mark.asyncio
    async def test_register_mints_token_and_attaches_bearer(self, tmp_path, monkeypatch):
        """Credentials locaux + mint OK → register avec Authorization: Bearer."""
        import hub_socle.hub_client as hub_client
        monkeypatch.setattr(hub_client, "CREDENTIALS_FILE", str(tmp_path / ".hub_credentials"))

        hub = HubClient()
        hub._credentials = None
        # Simuler des credentials chargés du fichier (client_id + secret, pas de token)
        hub._load_credentials_from_file = lambda: True
        from hub_socle.hub_client import HubCredentials
        hub._credentials = HubCredentials(client_id="sa_owner", client_secret="sec_valid")

        mock_http = MagicMock()
        mock_http.post = AsyncMock(side_effect=[_token_response(), _register_ok_response()])
        hub._get_client = AsyncMock(return_value=mock_http)

        ok = await hub._do_register()

        assert ok is True
        assert mock_http.post.await_count == 2
        # 1er appel : mint du token
        mint_url = mock_http.post.await_args_list[0].args[0]
        assert mint_url.endswith("/api/auth/token")
        # 2e appel : register AVEC header Bearer
        reg_call = _register_call(mock_http)
        headers = reg_call.kwargs.get("headers")
        assert headers is not None
        assert headers["Authorization"] == "Bearer tok_abc123"
        # Credentials rafraîchis par la réponse du Hub
        assert hub._credentials.client_id == "sa_new123"

    @pytest.mark.asyncio
    async def test_first_register_without_credentials_sends_no_header(self, tmp_path, monkeypatch):
        """Première inscription (aucun credential) → register sans header."""
        import hub_socle.hub_client as hub_client
        monkeypatch.setattr(hub_client, "CREDENTIALS_FILE", str(tmp_path / ".hub_credentials"))

        hub = HubClient()
        hub._credentials = None

        mock_http = MagicMock()
        mock_http.post = AsyncMock(return_value=_register_ok_response())
        hub._get_client = AsyncMock(return_value=mock_http)

        ok = await hub._do_register()

        assert ok is True
        # Un seul appel HTTP : le register (pas de mint possible sans credentials)
        mock_http.post.assert_awaited_once()
        reg_call = _register_call(mock_http)
        # Contrat Task 5 : le marqueur idempotent part sur CHAQUE register ;
        # sans credentials, PAS de header Authorization (intention du test).
        assert reg_call.kwargs.get("headers") == {"X-Hub-Register-Idempotent": "1"}

    @pytest.mark.asyncio
    async def test_cached_valid_token_reused_without_mint(self, tmp_path, monkeypatch):
        """Token en cache encore valide → réutilisé, aucun appel mint."""
        import hub_socle.hub_client as hub_client
        from hub_socle.hub_client import HubCredentials
        monkeypatch.setattr(hub_client, "CREDENTIALS_FILE", str(tmp_path / ".hub_credentials"))

        hub = HubClient()
        hub._credentials = HubCredentials(
            client_id="sa_owner",
            client_secret="sec_valid",
            access_token="tok_cached",
            token_expires_at=datetime.now(timezone.utc) + timedelta(minutes=10),
        )

        mock_http = MagicMock()
        mock_http.post = AsyncMock(return_value=_register_ok_response())
        hub._get_client = AsyncMock(return_value=mock_http)

        ok = await hub._do_register()

        assert ok is True
        mock_http.post.assert_awaited_once()  # register uniquement
        reg_call = _register_call(mock_http)
        # Marqueur idempotent toujours présent (contrat Task 5) + Bearer cache.
        assert reg_call.kwargs.get("headers") == {
            "X-Hub-Register-Idempotent": "1",
            "Authorization": "Bearer tok_cached",
        }

    @pytest.mark.asyncio
    async def test_mint_failure_falls_back_to_legacy_register(self, tmp_path, monkeypatch):
        """Mint refusé (secret invalide) → register quand même, sans header."""
        import hub_socle.hub_client as hub_client
        from hub_socle.hub_client import HubCredentials
        monkeypatch.setattr(hub_client, "CREDENTIALS_FILE", str(tmp_path / ".hub_credentials"))

        hub = HubClient()
        hub._credentials = HubCredentials(client_id="sa_owner", client_secret="sec_rotated")

        mint_401 = MagicMock()
        mint_401.status_code = 401
        mock_http = MagicMock()
        mock_http.post = AsyncMock(side_effect=[mint_401, _register_ok_response()])
        hub._get_client = AsyncMock(return_value=mock_http)

        ok = await hub._do_register()

        assert ok is True
        assert mock_http.post.await_count == 2
        reg_call = _register_call(mock_http)
        # Mint refusé → PAS de Bearer, mais le marqueur idempotent part quand
        # même (contrat Task 5 : sur CHAQUE POST register).
        assert reg_call.kwargs.get("headers") == {"X-Hub-Register-Idempotent": "1"}


class TestRecoverCredentialsWithToken:
    @pytest.mark.asyncio
    async def test_recover_mints_token_and_attaches_bearer(self, tmp_path, monkeypatch):
        """Self-healing avec credentials locaux → register authentifié aussi."""
        import hub_socle.hub_client as hub_client
        from hub_socle.hub_client import HubCredentials
        monkeypatch.setattr(hub_client, "CREDENTIALS_FILE", str(tmp_path / ".hub_credentials"))

        hub = HubClient()
        hub._credentials = HubCredentials(client_id="sa_owner", client_secret="sec_valid")

        response = MagicMock()
        response.status_code = 200
        response.json.return_value = {
            "is_new": False,
            "credentials": {"client_id": "sa_owner", "client_secret": "secret_fresh"},
        }
        mock_http = MagicMock()
        mock_http.post = AsyncMock(side_effect=[_token_response(), response])
        hub._get_client = AsyncMock(return_value=mock_http)

        ok = await hub._recover_credentials()

        assert ok is True
        assert mock_http.post.await_count == 2
        reg_call = _register_call(mock_http)
        # Marqueur idempotent toujours présent (contrat Task 5) + Bearer minté.
        assert reg_call.kwargs.get("headers") == {
            "X-Hub-Register-Idempotent": "1",
            "Authorization": "Bearer tok_abc123",
        }
        assert hub._credentials.client_secret == "secret_fresh"
