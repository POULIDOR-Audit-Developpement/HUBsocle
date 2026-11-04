# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""Tests du fallback credentials M2M depuis l'environnement (port exemple-app).

Déploiements pilotés : M2M_CLIENT_ID/M2M_CLIENT_SECRET fournis par l'env
quand aucun fichier credentials n'existe encore. Version inconnue → le
register complet (rotation M2M) s'exécute au premier démarrage.
"""
import os
import tempfile
from unittest.mock import AsyncMock, patch

import pytest

from hub_socle import hub_client as hc
from hub_socle.hub_client import HubClient, HubCredentials
from hub_socle.config import get_settings


@pytest.fixture
def isolated_client(tmp_path, monkeypatch):
    """HubClient avec fichier credentials isolé."""
    monkeypatch.setattr(hc, "CREDENTIALS_FILE", str(tmp_path / ".hub_credentials"))
    return HubClient()


class TestLoadCredentialsFromEnv:
    def test_env_complete_loads_credentials(self, isolated_client, monkeypatch):
        monkeypatch.setattr(get_settings(), "M2M_CLIENT_ID", "cid_env")
        monkeypatch.setattr(get_settings(), "M2M_CLIENT_SECRET", "sec_env")

        assert isolated_client._load_credentials_from_env() is True
        assert isolated_client._credentials.client_id == "cid_env"
        assert isolated_client._credentials.client_secret == "sec_env"
        # Version inconnue → le register complet se déclenchera
        assert isolated_client._credentials.version is None

    def test_env_partial_missing_secret_returns_false(self, isolated_client, monkeypatch):
        monkeypatch.setattr(get_settings(), "M2M_CLIENT_ID", "cid_env")
        monkeypatch.setattr(get_settings(), "M2M_CLIENT_SECRET", None)
        assert isolated_client._load_credentials_from_env() is False
        assert isolated_client._credentials is None

    def test_env_blank_values_return_false(self, isolated_client, monkeypatch):
        monkeypatch.setattr(get_settings(), "M2M_CLIENT_ID", "   ")
        monkeypatch.setattr(hc, "M2M_CLIENT_SECRET", "sec", raising=False)
        assert isolated_client._load_credentials_from_env() is False

    async def test_register_uses_env_credentials_and_registers(self, isolated_client, monkeypatch):
        """Fichier absent + env complète → register complet (version inconnue)."""
        monkeypatch.setattr(get_settings(), "M2M_CLIENT_ID", "cid_env")
        monkeypatch.setattr(get_settings(), "M2M_CLIENT_SECRET", "sec_env")

        do_register = AsyncMock(return_value=True)
        sync_state = AsyncMock(return_value=None)
        monkeypatch.setattr(isolated_client, "_do_register", do_register)
        monkeypatch.setattr(isolated_client, "_sync_state_to_hub", sync_state)
        # Fichier credentials absent
        monkeypatch.setattr(isolated_client, "_load_credentials_from_file", lambda: False)
        monkeypatch.setattr(isolated_client, "_register_in_progress", False)

        result = await isolated_client.register()

        assert result is True
        do_register.assert_awaited_once()
        sync_state.assert_not_awaited()
