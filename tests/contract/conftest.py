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
- CONTRACT_USER2_TOKEN (optionnel) : jeton Hub AVEC le rôle **user** sur
  l'app ciblée, sub DIFFÉRENT de l'admin — alimente les tests de
  cloisonnement inter-owner items (403 « Action réservée au
  propriétaire »). Absent → ces tests sont skippés avec un message
  actionnable.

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
# Clients authentifiés complémentaires
# ---------------------------------------------------------------------------


@pytest.fixture(scope="session")
def user2_client(base_url: str, user2_token: str) -> httpx.Client:
    """2ᵉ utilisateur AVEC rôle user (sub différent de l'admin) — tests de
    cloisonnement inter-owner items (403 « Action réservée au
    propriétaire », isolation de liste)."""
    with httpx.Client(
        base_url=base_url,
        headers={"Authorization": f"Bearer {user2_token}"},
        timeout=TIMEOUT,
    ) as client:
        yield client


@pytest.fixture(scope="session")
def user2_token() -> str:
    """Jeton AVEC rôle user (2ᵉ utilisateur) — tests cloisonnement items.
    Optionnel : skip actionnable."""
    token = _env("CONTRACT_USER2_TOKEN")
    if not token:
        pytest.skip(
            "CONTRACT_USER2_TOKEN absent — tests de cloisonnement "
            "inter-owner items skippés. Créez un 2ᵉ utilisateur Hub AVEC "
            "le rôle user sur l'app cible (POST /api/users/{id}/apps "
            '{"assignments": [{"app_id": <id>, "role": "user"}]}) puis '
            "exportez son jeton (POST /api/auth/token, "
            "grant_type=password)."
        )
    return token
