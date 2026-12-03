# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""Sonde M2M au boot (`_boot_m2m_probe`, lifespan) — reprise automatique
après approbation sur Hub strict (labo 03/12/2026).

Une app nouvelle s'enregistre en `pending` avec un service account inactif :
register 200 (credentials stockées) puis mint 403 « Service account
désactivé ». Les credentials sont conservées (cf.
test_hub_client_403_cooldown.py) ; après approbation admin — qui active le
SA SANS rotation du secret — l'app doit se rétablir SEULE. La sonde au boot
ne doit donc plus être conditionnée à IS_SHARED : elle mint dès que l'app
est enregistrée (pose `is_m2m_unavailable` → santé véridique) et, tant que
le mint est refusé, la lifespan lance `hub_reconnection_loop` qui re-sonde
jusqu'au premier 200.
"""
from unittest.mock import AsyncMock, MagicMock

import pytest

import hub_socle.app as app_module


@pytest.fixture
def registered_not_shared_hub(monkeypatch):
    """hub_client vu par hub_socle.app : app ENREGISTRÉE mais mint M2M refusé
    (app pending sur Hub strict), IS_SHARED=false (défaut).

    `_boot_m2m_probe` est résolu ici — et non par un import au niveau module
    — pour que le rouge soit lisible test par test : tant que la fonction
    n'existe pas, les 5 tests de sonde sont en ERROR (ImportError) sans
    casser la collection."""
    from hub_socle.app import _boot_m2m_probe
    monkeypatch.setitem(globals(), "_boot_m2m_probe", _boot_m2m_probe)
    hub = MagicMock()
    hub.is_registered = True
    hub.get_m2m_token = AsyncMock(return_value=None)
    hub.discover_services = AsyncMock(return_value=[])
    monkeypatch.setattr(app_module, "hub_client", hub)
    return hub


async def test_boot_probe_mints_when_registered_not_shared(registered_not_shared_hub):
    hub = registered_not_shared_hub
    assert await _boot_m2m_probe(registered=True, is_shared=False) == (0, False)
    assert hub.get_m2m_token.await_count == 1, "la sonde M2M au boot ne doit pas dépendre de IS_SHARED"
    hub.discover_services.assert_not_awaited()

async def test_boot_probe_ok_when_token_returns(registered_not_shared_hub):
    registered_not_shared_hub.get_m2m_token = AsyncMock(return_value="tok")
    assert await _boot_m2m_probe(registered=True, is_shared=False) == (0, True)

async def test_boot_probe_skips_when_not_registered(registered_not_shared_hub):
    assert await _boot_m2m_probe(registered=False, is_shared=False) == (0, False)
    registered_not_shared_hub.get_m2m_token.assert_not_awaited()

async def test_boot_probe_discovers_when_shared(registered_not_shared_hub):
    registered_not_shared_hub.discover_services = AsyncMock(return_value=[object(), object()])
    registered_not_shared_hub.get_m2m_token = AsyncMock(return_value="tok")
    assert await _boot_m2m_probe(registered=True, is_shared=True) == (2, True)
    registered_not_shared_hub.discover_services.assert_awaited_once()

async def test_boot_probe_survives_discovery_error(registered_not_shared_hub):
    registered_not_shared_hub.discover_services = AsyncMock(side_effect=RuntimeError("hub injoignable"))
    assert await _boot_m2m_probe(registered=True, is_shared=True) == (0, False)
