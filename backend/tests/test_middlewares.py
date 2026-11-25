# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""Tests des middlewares/options créés par `create_app` (socle 2.30.5).

Porté du comportement d'exemple-app 0.21.3 (main.py) — upstream vague B8 :
- `CatchExceptionsMiddleware` : une exception non gérée renvoie un 500 JSON
  retraversé par CORS (en-têtes présents) ;
- `cors_methods` : une app qui expose du PATCH personnalise allow_methods
  (le preflight OPTIONS PATCH est alors accepté).
"""
import os
import sys

os.environ.setdefault("UPLOADS_DIR", "/tmp/socle_test_uploads")

import pytest
from httpx import ASGITransport, AsyncClient

from hub_socle import create_app


def _app(cors_methods=None, raise_on_call=False):
    from fastapi import APIRouter

    router = APIRouter()

    if raise_on_call:
        @router.get("/boom")
        async def boom():
            raise RuntimeError("panne masquée sinon")
    else:
        @router.patch("/toggle")
        async def toggle():
            return {"ok": True}

    return create_app(routers=[router], cors_methods=cors_methods)


@pytest.mark.asyncio
async def test_unhandled_exception_returns_500_json_with_cors():
    app = _app(raise_on_call=True)
    async with AsyncClient(
        transport=ASGITransport(app=app), base_url="http://test"
    ) as ac:
        r = await ac.get(
            "/boom", headers={"Origin": "http://localhost:4250"}
        )
    assert r.status_code == 500
    assert r.json() == {"detail": "Erreur interne du serveur"}
    # la réponse 500 a retraversé CORS
    assert r.headers.get("access-control-allow-origin") == "http://localhost:4250"


@pytest.mark.asyncio
async def test_cors_methods_patch_preflight_accepted():
    app = _app(cors_methods=["GET", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"])
    async with AsyncClient(
        transport=ASGITransport(app=app), base_url="http://test"
    ) as ac:
        r = await ac.options(
            "/toggle",
            headers={
                "Origin": "http://localhost:4250",
                "Access-Control-Request-Method": "PATCH",
            },
        )
    assert r.status_code == 200
    assert "PATCH" in r.headers.get("access-control-allow-methods", "")


@pytest.mark.asyncio
async def test_cors_methods_default_excludes_patch():
    app = _app()
    async with AsyncClient(
        transport=ASGITransport(app=app), base_url="http://test"
    ) as ac:
        r = await ac.options(
            "/toggle",
            headers={
                "Origin": "http://localhost:4250",
                "Access-Control-Request-Method": "PATCH",
            },
        )
    assert r.status_code == 400  # préflight refusé par le CORS par défaut
    assert "PATCH" not in r.headers.get("access-control-allow-methods", "")
