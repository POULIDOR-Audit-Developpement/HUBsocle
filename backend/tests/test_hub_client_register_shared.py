# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""
FIX AN-3 (banc 2.23.1) : register() court-circuité ne propage pas IS_SHARED.

Quand les credentials sont chargés depuis le cache (/app/storage/.hub_credentials),
register() fait return True après _push_deps_to_hub() sans jamais envoyer l'état
is_shared courant → changer IS_SHARED dans le .env + restart ne propage rien au Hub.

Contrat attendu : sur CHAQUE register réussi (credentials en cache ou non),
le client pousse l'état is_shared courant au Hub via PUT /api/apps/me/shared
(endpoint dédié du Hub, cf. HUB_base routes/apps.py) — best-effort.
"""
from unittest.mock import AsyncMock, MagicMock

import pytest

import hub_socle.hub_client as hub_client_module
from hub_socle.hub_client import HubClient


def _write_cached_credentials(monkeypatch, tmp_path, client_id="sa_cached", secret="secret_cached"):
    """Prépare un fichier de credentials → register() prend le chemin « cache ».

    3e ligne = version courante : le chemin « sync simple » exige que la
    version du dernier enregistrement corresponde à APP_VERSION — un fichier
    dont la version diffère (ou legacy 2 lignes) déclenche un register complet.
    """
    from hub_socle.config import APP_VERSION
    monkeypatch.setattr(
        hub_client_module, "CREDENTIALS_FILE", str(tmp_path / ".hub_credentials")
    )
    with open(hub_client_module.CREDENTIALS_FILE, "w") as f:
        f.write(f"{client_id}\n{secret}\n{APP_VERSION}")


def _mock_http():
    """HTTP mock : POST /api/auth/token → 200 token ; request() (call_hub_endpoint) → 200."""
    http = MagicMock()

    token_resp = MagicMock()
    token_resp.status_code = 200
    token_resp.json.return_value = {"access_token": "m2m_tok"}

    ok_resp = MagicMock()
    ok_resp.status_code = 200
    ok_resp.json.return_value = {}
    ok_resp.text = ""

    http.post = AsyncMock(return_value=token_resp)
    http.request = AsyncMock(return_value=ok_resp)
    return http


class TestRegisterCachedPushesSharedState:
    @pytest.mark.asyncio
    async def test_register_with_cached_credentials_pushes_is_shared(self, monkeypatch, tmp_path):
        _write_cached_credentials(monkeypatch, tmp_path)
        hub = HubClient()
        http = _mock_http()
        hub._get_client = AsyncMock(return_value=http)

        ok = await hub.register()

        assert ok is True
        shared_calls = [
            c for c in http.request.await_args_list
            if c.args and str(c.args[1]).endswith("/api/apps/me/shared")
        ]
        assert shared_calls, (
            "register() avec credentials en cache doit pousser l'état is_shared "
            "au Hub (PUT /api/apps/me/shared) — sinon IS_SHARED du .env ne propage jamais"
        )
        call = shared_calls[0]
        assert call.args[0] == "PUT"
        assert call.kwargs["params"] == {"is_shared": hub.settings.IS_SHARED}

    @pytest.mark.asyncio
    async def test_register_cached_survive_un_hub_ko(self, monkeypatch, tmp_path):
        """Best-effort : un échec de la poussée is_shared ne fait pas échouer le register."""
        _write_cached_credentials(monkeypatch, tmp_path)
        hub = HubClient()

        token_resp = MagicMock()
        token_resp.status_code = 200
        token_resp.json.return_value = {"access_token": "m2m_tok"}

        http = MagicMock()
        http.post = AsyncMock(return_value=token_resp)
        http.request = AsyncMock(side_effect=RuntimeError("hub down"))
        hub._get_client = AsyncMock(return_value=http)

        ok = await hub.register()
        assert ok is True
