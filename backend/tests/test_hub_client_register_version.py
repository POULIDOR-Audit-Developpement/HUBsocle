# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""
Tests du ré-enregistrement hub_client sur changement de version.

Bug corrigé côté template (2.30.x), porté ici (socle 2.28.0) :
- Des credentials présents sur disque faisaient court-circuiter register()
  même quand la VERSION de l'app avait changé : la carte du hub gardait
  l'ancienne version déclarée. Fix : la 3e ligne du fichier credentials
  porte la version du dernier enregistrement effectif ; si elle diffère de
  APP_VERSION courante → ré-enregistrement complet (rotation M2M).
- Fichier legacy (2 lignes, sans version) : traité comme « version
  inconnue » → ré-enregistrement.
"""
from unittest.mock import AsyncMock, patch

import pytest

from hub_socle.hub_client import HubCredentials, hub_client
from hub_socle.config import APP_VERSION

pytestmark = pytest.mark.asyncio


class TestVersionTracking:
    async def test_credentials_roundtrip_keeps_version(self, tmp_path, monkeypatch):
        """Le fichier credentials 3 lignes conserve la version."""
        from hub_socle import hub_client as hc
        monkeypatch.setattr(hc, "CREDENTIALS_FILE", str(tmp_path / "creds"))

        hub_client._credentials = HubCredentials(
            client_id="cid", client_secret="sec", version="1.2.3"
        )
        hub_client._save_credentials_to_file()
        hub_client._credentials = None

        assert hub_client._load_credentials_from_file() is True
        assert hub_client._credentials.version == "1.2.3"
        # Nettoyage : ne pas polluer d'autres tests
        hub_client._credentials = None

    async def test_legacy_two_line_file_means_unknown_version(self, tmp_path, monkeypatch):
        """Fichier legacy 2 lignes → version None → ré-enregistrement."""
        from hub_socle import hub_client as hc
        creds_file = tmp_path / "creds"
        creds_file.write_text("cid\nsec\n")
        monkeypatch.setattr(hc, "CREDENTIALS_FILE", str(creds_file))

        assert hub_client._load_credentials_from_file() is True
        assert hub_client._credentials.version is None
        hub_client._credentials = None

    async def test_register_reinvoked_when_version_changed(self, monkeypatch):
        """Credentials chargés + version différente → _do_register complet."""
        monkeypatch.setattr(
            hub_client, "_load_credentials_from_file",
            lambda: True,
        )
        monkeypatch.setattr(
            hub_client, "_credentials",
            HubCredentials(client_id="cid", client_secret="sec", version="0.0.1"),
        )
        do_register = AsyncMock(return_value=True)
        sync_state = AsyncMock(return_value=None)
        monkeypatch.setattr(hub_client, "_do_register", do_register)
        monkeypatch.setattr(hub_client, "_sync_state_to_hub", sync_state)

        result = await hub_client.register()

        assert result is True
        do_register.assert_awaited_once()
        sync_state.assert_not_awaited()

    async def test_register_syncs_state_when_version_matches(self, monkeypatch):
        """Credentials chargés + même version → pas de ré-enregistrement."""
        monkeypatch.setattr(
            hub_client, "_load_credentials_from_file",
            lambda: True,
        )
        monkeypatch.setattr(
            hub_client, "_credentials",
            HubCredentials(client_id="cid", client_secret="sec", version=APP_VERSION),
        )
        do_register = AsyncMock(return_value=True)
        sync_state = AsyncMock(return_value=None)
        monkeypatch.setattr(hub_client, "_do_register", do_register)
        monkeypatch.setattr(hub_client, "_sync_state_to_hub", sync_state)

        result = await hub_client.register()

        assert result is True
        do_register.assert_not_awaited()
        sync_state.assert_awaited_once()
