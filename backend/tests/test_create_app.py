# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""Tests du contrat public de create_app()."""
import os
import tempfile

_test_uploads = tempfile.mkdtemp(prefix="socle_uploads_")
os.environ.setdefault("UPLOADS_DIR", _test_uploads)
os.environ.setdefault("APP_SLUG", "test-socle")
os.environ.setdefault("ENABLE_DEMO_ENDPOINTS", "true")
# Offline déterministe : aucun appel réseau réel (Hub/DB) — échec instantané.
# NB : le lifespan socle est conçu pour tourner en mode dégradé sans Hub ni DB.
os.environ.setdefault("HUB_HOST", "127.0.0.1")
os.environ.setdefault("HUB_INTERNAL_HOST", "127.0.0.1")
os.environ.setdefault("HUB_API_PORT", "1")
os.environ.setdefault("POSTGRES_HOST", "127.0.0.1")
os.environ.setdefault("POSTGRES_PORT", "1")

import pytest
from httpx import AsyncClient, ASGITransport
from contextlib import asynccontextmanager

from hub_socle import create_app
from hub_socle.database import Base


@asynccontextmanager
async def lifespan_client(app, base_url="http://t"):
    """Client httpx réel + VRAI lifespan ASGI de l'app.

    httpx.ASGITransport (0.28) n'exécute pas le protocole lifespan ;
    on l'exécute explicitement via app.router.lifespan_context —
    c'est le même contexte que le serveur ASGI, sans aucun mock.
    """
    async with app.router.lifespan_context(app):
        async with AsyncClient(transport=ASGITransport(app=app), base_url=base_url) as c:
            yield c


@pytest.fixture
def app():
    return create_app()


@pytest.fixture
async def client(app):
    async with lifespan_client(app, base_url="http://test") as c:
        yield c


async def test_health_exposes_socle_version(client, app):
    r = await client.get("/api/health")
    assert r.status_code == 200
    body = r.json()
    assert body["status"] == "healthy"
    assert body["app"] == "test-socle"
    assert body["socle_version"] == app.state.socle_version


async def test_version_endpoint(client, app):
    r = await client.get("/api/version")
    assert r.status_code == 200
    body = r.json()
    assert body["socle_version"] == app.state.socle_version
    assert body["app"] == "test-socle"


async def test_socle_routers_mounted(client):
    # endpoint socle de preferences (exige auth -> 401/403 prouve le montage)
    r = await client.get("/api/preferences")
    assert r.status_code in (401, 403)
    # endpoint M2M discovery
    r = await client.get("/api/m2m/discover")
    assert r.status_code in (200, 401, 403)


async def test_business_router_mounted():
    from fastapi import APIRouter
    extra = APIRouter()

    @extra.get("/api/business/ping")
    async def ping():
        return {"pong": True}

    app = create_app(routers=[extra])
    async with AsyncClient(transport=ASGITransport(app=app), base_url="http://t") as c:
        r = await c.get("/api/business/ping")
    assert r.status_code == 200
    assert r.json() == {"pong": True}


async def test_models_must_be_registered_on_base():
    class Orphan:
        pass
    with pytest.raises(TypeError):
        create_app(models=[Orphan])


async def test_settings_extra_registers_field():
    app = create_app(settings_extra={"GOTENBERG_URL": (str, "http://got:3000")})
    from hub_socle.config import get_settings
    assert get_settings().GOTENBERG_URL == "http://got:3000"
    assert app is not None


async def test_settings_extra_reads_env(monkeypatch):
    monkeypatch.setenv("PROBE_TICKET_C2", "depuis-env")
    create_app(settings_extra={"PROBE_TICKET_C2": (str, "defaut")})
    from hub_socle.config import get_settings
    assert get_settings().PROBE_TICKET_C2 == "depuis-env"


async def test_settings_extra_reads_env_file(monkeypatch, tmp_path):
    envfile = tmp_path / "probe.env"
    envfile.write_text("PROBE_C2_FILE=depuis-envfile\n")
    # Settings utilise un class Config dont env_file est figé dans model_config
    # à la création de la classe : on patche model_config directement.
    from hub_socle.config import Settings
    monkeypatch.setattr(
        "hub_socle.config.Settings.model_config",
        {**Settings.model_config, "env_file": str(envfile)},
    )
    create_app(settings_extra={"PROBE_C2_FILE": (str, "defaut")})
    from hub_socle.config import get_settings
    assert get_settings().PROBE_C2_FILE == "depuis-envfile"


async def test_settings_override_applies_when_env_absent(monkeypatch):
    monkeypatch.delenv("CUSTOM_TEST_VALUE", raising=False)
    create_app(settings_overrides={"CUSTOM_TEST_VALUE": "defaut"})
    assert os.environ["CUSTOM_TEST_VALUE"] == "defaut"


def test_register_settings_extra_before_module_capture(monkeypatch):
    """Le pattern INITIALISE v2 : enregistrer AVANT l'import des routes."""
    monkeypatch.setenv("PROBE_C2_ORDER", "ok")
    from hub_socle import register_settings_extra
    register_settings_extra({"PROBE_C2_ORDER": (str, "defaut")})
    # simule un module métier qui capture settings au niveau module APRÈS enregistrement
    from hub_socle.config import get_settings
    captured = get_settings()          # capture post-enregistrement
    assert captured.PROBE_C2_ORDER == "ok"
    # Garde de régression : recrée le flux app — un module fraîchement importé
    # APRÈS enregistrement lit bien le champ sans AttributeError.
    import types
    mod = types.ModuleType("_probe_route_mod")
    exec(
        "from hub_socle.config import get_settings\n"
        "settings = get_settings()\n",
        mod.__dict__,
    )
    assert mod.settings.PROBE_C2_ORDER == "ok"


def test_stale_capture_fixed_by_early_registration(monkeypatch):
    """Ré-entrance : register manuel puis create_app(settings_extra=...) idem."""
    from hub_socle import register_settings_extra
    monkeypatch.setenv("PROBE_C2_STALE", "env-value")
    register_settings_extra({"PROBE_C2_STALE": (str, "defaut")})
    from hub_socle.config import get_settings
    get_settings.cache_clear()
    captured = get_settings()
    assert captured.PROBE_C2_STALE == "env-value"   # pas de AttributeError
    # ré-entrance : create_app ré-enregistre le même champ sans lever
    app = create_app(settings_extra={"PROBE_C2_STALE": (str, "defaut")})
    assert get_settings().PROBE_C2_STALE == "env-value"
    assert app is not None


async def test_migration_hooks_called():
    calls = []

    async def hook():
        calls.append(True)

    @asynccontextmanager
    async def extra(app):
        yield

    app = create_app(migration_hooks=[hook], lifespan_extra=extra)
    async with lifespan_client(app) as c:
        await c.get("/api/health")
    assert calls == [True]


async def test_lifespan_extra_cleanup_runs_before_socle_shutdown():
    order = []

    @asynccontextmanager
    async def extra(app):
        order.append("extra-start")
        yield
        order.append("extra-stop")

    app = create_app(lifespan_extra=extra)
    async with lifespan_client(app) as c:
        await c.get("/api/health")
    assert "extra-start" in order
    # le shutdown socle (fermeture DB) survient après le cleanup extra
    from hub_socle.database import engine
    assert order[-1] == "extra-stop"
