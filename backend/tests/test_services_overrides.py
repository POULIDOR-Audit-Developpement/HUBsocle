# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""Tests du câblage services_overrides (storage).

Contrat (spec §5.2) :
- create_app(services_overrides={"storage": impl}) remplace
  hub_socle.storage.storage_manager (setattr module) ET enregistre l'impl
  dans le registre sous "storage_manager" ;
- les routes backup résolvent storage_manager À L'APPEL (proxy) :
  un endpoint backup qui touche le storage doit utiliser le stub ;
- sans override, le singleton par défaut reste en place.
"""
import os
import tempfile

_test_uploads = tempfile.mkdtemp(prefix="socle_ovr_")
os.environ.setdefault("UPLOADS_DIR", _test_uploads)
os.environ.setdefault("APP_SLUG", "test-ovr")

import pytest
from httpx import AsyncClient, ASGITransport
from sqlalchemy.ext.asyncio import create_async_engine, AsyncSession, async_sessionmaker

from hub_socle import create_app
from hub_socle import storage as storage_module
from hub_socle.auth import TokenPayload
from hub_socle.config import get_settings
from hub_socle.database import Base, get_db
from hub_socle.services import get_service


class StubStorage:
    """Ne remplace pas l'interface complète : suffit à prouver le branchement."""

    def __init__(self):
        self.calls = []

    async def get_storage_stats(self):
        self.calls.append("get_storage_stats")
        return {"stub": True}


@pytest.fixture
def stub():
    return StubStorage()


@pytest.fixture(autouse=True)
def _restore_storage_singleton():
    """Le setattr module est un état GLOBAL : restaurer le singleton par défaut
    et purger le registre après chaque test pour ne pas contaminer la suite."""
    original = storage_module.storage_manager
    yield
    storage_module.storage_manager = original
    from hub_socle import services as services_module
    services_module._services.pop("storage_manager", None)


def _admin_token() -> TokenPayload:
    """Token admin mocké — mêmes champs que conftest.create_mock_token."""
    return TokenPayload(
        sub="admin",
        apps={get_settings().APP_SLUG: "admin"},
        token_type="user",
        exp=9999999999,
        iat=1000000000,
        jti="test-ovr-token-id",
    )


def test_override_replaces_module_singleton(stub):
    create_app(services_overrides={"storage": stub})
    assert storage_module.storage_manager is stub


def test_override_registered_in_registry(stub):
    create_app(services_overrides={"storage": stub})
    assert get_service("storage_manager") is stub


async def test_backup_route_resolves_injected_storage(stub, mock_hub_auth):
    """Un endpoint backup qui touche le storage doit utiliser le stub.

    Endpoint réel : GET /api/admin/backup/estimate (backup.py:339, admin,
    appelle storage_manager.get_storage_stats() ligne 384). Auth mockée
    selon le pattern conftest (mock_hub_auth.decode_token -> TokenPayload),
    DB remplacée par SQLite mémoire (pattern app_with_db).
    """
    mock_hub_auth.decode_token.return_value = _admin_token()
    engine = create_async_engine("sqlite+aiosqlite:///:memory:", echo=False)
    async with engine.begin() as conn:
        await conn.run_sync(Base.metadata.create_all)
    maker = async_sessionmaker(engine, class_=AsyncSession, expire_on_commit=False)

    async def override_get_db():
        async with maker() as session:
            yield session

    app = create_app(services_overrides={"storage": stub})
    app.dependency_overrides[get_db] = override_get_db
    try:
        async with AsyncClient(transport=ASGITransport(app=app), base_url="http://t") as c:
            r = await c.get("/api/admin/backup/estimate",
                            headers={"Authorization": "Bearer x"})
    finally:
        app.dependency_overrides.clear()
        await engine.dispose()
    assert r.status_code == 200, r.text
    assert stub.calls, "le stub n'a pas été utilisé par la route backup"


def test_no_override_keeps_default_storage():
    default = storage_module.storage_manager
    create_app()
    assert storage_module.storage_manager is default
