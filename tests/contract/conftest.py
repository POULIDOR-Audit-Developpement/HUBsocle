# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)
"""Fixtures de la suite de contrat — HTTP noir backend-agnostique.

Variables d'environnement :
- CONTRACT_BASE_URL (requis) : base de l'app ciblée, ex.
  http://localhost:46901 (canary-rust) ou http://localhost:46900
  (canary-socle).
- CONTRACT_ADMIN_TOKEN (requis) : jeton Hub (POST /api/auth/token,
  grant_type=password) d'un utilisateur ayant le rôle **admin SUR l'app
  ciblée** (Hub → rôle assigné par /api/users/{id}/apps, pattern banc).
- CONTRACT_USER_TOKEN (optionnel) : jeton Hub SANS rôle sur l'app
  ciblée — alimente les tests 403 « Rôle insuffisant ». Absent → ces
  tests sont skippés avec un message actionnable.

Le client HTTP est httpx (déjà dépendance du socle côté Python).
"""

from __future__ import annotations

import os

import httpx
import pytest

TIMEOUT = httpx.Timeout(30.0)

MISSING_ENV_MSG = (
    "CONTRACT_BASE_URL / CONTRACT_ADMIN_TOKEN absents — suite de contrat "
    "skippée. Exécution : export CONTRACT_BASE_URL=http://localhost:46901 "
    "CONTRACT_ADMIN_TOKEN=<jeton Hub rôle admin sur l'app cible> "
    "[CONTRACT_USER_TOKEN=<jeton sans rôle, tests 403>] puis "
    "`make test-contract` (depuis HUBsocle/)."
)


def _env(name: str) -> str:
    return (os.environ.get(name) or "").strip()


# ---------------------------------------------------------------------------
# Session — env + clients
# ---------------------------------------------------------------------------


@pytest.fixture(scope="session")
def base_url() -> str:
    url = _env("CONTRACT_BASE_URL")
    if not url:
        pytest.skip(MISSING_ENV_MSG)
    return url.rstrip("/")


@pytest.fixture(scope="session")
def admin_token() -> str:
    token = _env("CONTRACT_ADMIN_TOKEN")
    if not token:
        pytest.skip(MISSING_ENV_MSG)
    return token


@pytest.fixture(scope="session")
def user_token() -> str:
    """Jeton SANS rôle applicatif (tests 403). Optionnel : skip actionnable."""
    token = _env("CONTRACT_USER_TOKEN")
    if not token:
        pytest.skip(
            "CONTRACT_USER_TOKEN absent — tests 403 skippés. Créez un "
            "utilisateur Hub sans rôle sur l'app cible puis exportez son "
            "jeton (POST /api/auth/token, grant_type=password)."
        )
    return token


@pytest.fixture(scope="session")
def admin_client(base_url: str, admin_token: str) -> httpx.Client:
    with httpx.Client(
        base_url=base_url,
        headers={"Authorization": f"Bearer {admin_token}"},
        timeout=TIMEOUT,
    ) as client:
        yield client


@pytest.fixture(scope="session")
def anon_client(base_url: str) -> httpx.Client:
    with httpx.Client(base_url=base_url, timeout=TIMEOUT) as client:
        yield client


@pytest.fixture(scope="session")
def user_client(base_url: str, user_token: str) -> httpx.Client:
    with httpx.Client(
        base_url=base_url,
        headers={"Authorization": f"Bearer {user_token}"},
        timeout=TIMEOUT,
    ) as client:
        yield client


# ---------------------------------------------------------------------------
# Capacités — dialecte du router /api/items
#
# Le canari Python REMPLACE le router démo items du socle par son router
# métier (table app_items, name-based, sans PUT ni pagination — cf.
# APPS/canary-socle/backend/main.py) tandis que la variante Rust expose le
# contrat démo socle (PaginatedResponse, PUT, visibilité is_public). La
# suite détecte le dialecte et applique le contrat correspondant — un
# dialecte inconnu est un skip bruyant, jamais un faux vert.
# ---------------------------------------------------------------------------


@pytest.fixture(scope="session")
def items_dialect(admin_client: httpx.Client) -> str:
    response = admin_client.get("/api/items", params={"page": 1, "per_page": 5})
    if response.status_code != 200:
        pytest.skip(
            f"/api/items indisponible ({response.status_code}) — dialecte "
            "indéterminable, groupe items skippé."
        )
    payload = response.json()
    if isinstance(payload, dict) and "items" in payload:
        return "socle"
    if isinstance(payload, list):
        return "canari"
    pytest.skip(f"dialecte items inconnu : {str(payload)[:120]} — groupe items skippé.")


@pytest.fixture(scope="session")
def socle_items(items_dialect: str) -> str:
    if items_dialect != "socle":
        pytest.skip(
            f"router items de dialecte « {items_dialect} » — le contrat "
            "items socle (PaginatedResponse / PUT / is_public) ne "
            "s'applique pas ici (canari Python : router métier app_items, "
            "divergence structurelle documentée rapport G7 — pas un défaut "
            "de parité)."
        )
    return items_dialect


@pytest.fixture(scope="session")
def canari_items(items_dialect: str) -> str:
    if items_dialect != "canari":
        pytest.skip(
            f"router items de dialecte « {items_dialect} » — le contrat "
            "items canari (app_items name-based) ne s'applique pas ici."
        )
    return items_dialect
