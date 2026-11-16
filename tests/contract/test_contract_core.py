# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)
"""Contrat core — health, health/detailed, version, config, me, outbox.

Shapes pinnées depuis hub_socle/routes/core.py (vérité terrain Python
confirmée noir contre canary-socle) et rust/hub-client/src/core.rs.
Valables pour LES DEUX backends sans condition.
"""

from __future__ import annotations

from datetime import datetime

HEALTH_KEYS = {
    "status",
    "app",
    "version",
    "socle_version",
    "timestamp",
    "uptime_seconds",
    "hub_connected",
}

DETAILED_KEYS = {
    "status",
    "app",
    "timestamp",
    "uptime_seconds",
    "hub",
    "services",
    "outbox",
    "jwks_cache",
    "config",
}

HUB_KEYS = {"connected", "can_authenticate", "m2m_token_available", "api_url"}
SERVICES_KEYS = {"discovered_count", "cache_age_seconds", "services"}
OUTBOX_KEYS = {
    "total",
    "pending",
    "in_progress",
    "delivered",
    "failed",
    "last_message_at",
}
JWKS_KEYS = {
    "memory_cache",
    "persistent_cache",
    "pem_fallback",
    "jwks_available",
    "hub_reachable",
}
DETAILED_CONFIG_KEYS = {"is_shared", "debug"}

VERSION_KEYS = {"version", "socle_version", "app", "name"}
CONFIG_KEYS = {
    "app_slug",
    "app_name",
    "hub_frontend_url",
    "hub_api_url",
    "api_url",
}
ME_KEYS = {"username", "app_role", "is_service_account"}


def _parse_iso(value: str) -> datetime:
    return datetime.fromisoformat(value)


# ---------------------------------------------------------------------------
# /api/health — public
# ---------------------------------------------------------------------------


def test_health_shape_7_champs(anon_client):
    response = anon_client.get("/api/health")
    assert response.status_code == 200
    body = response.json()
    assert set(body.keys()) == HEALTH_KEYS, f"7 champs exacts : {body}"
    assert body["status"] == "healthy"
    assert isinstance(body["app"], str) and body["app"]
    assert isinstance(body["version"], str) and body["version"]
    # socle_version : chaîne (app conforme APP_SOCLE_TARGET / settings) ou
    # null (app dégradée) — jamais absent (le set ci-dessus le garantit).
    assert body["socle_version"] is None or isinstance(body["socle_version"], str)
    assert isinstance(body["hub_connected"], bool)
    assert isinstance(body["uptime_seconds"], (int, float))
    _parse_iso(body["timestamp"]), "timestamp ISO"


def test_health_version_socle_exposee(anon_client):
    """socle_version littéral (REFERENCE-APP-FINE.md §7 test 1) : l'app
    conforme au template expose la version socle ciblée, jamais null."""
    body = anon_client.get("/api/health").json()
    assert isinstance(body["socle_version"], str), (
        f"socle_version absent — APP_SOCLE_TARGET non propagé au conteneur "
        f"(compose) : {body['socle_version']!r}"
    )


# ---------------------------------------------------------------------------
# /api/health/detailed — public, blocs hub/services/outbox/jwks_cache/config
# ---------------------------------------------------------------------------


def test_health_detailed_blocs(anon_client):
    response = anon_client.get("/api/health/detailed")
    assert response.status_code == 200
    body = response.json()
    assert set(body.keys()) == DETAILED_KEYS
    assert set(body["app"].keys()) == {"slug", "name", "version"}
    assert set(body["hub"].keys()) == HUB_KEYS
    assert isinstance(body["hub"]["connected"], bool)
    assert isinstance(body["hub"]["can_authenticate"], bool)
    # m2m_token_available : true / False / None (null hors mode partagé)
    assert body["hub"]["m2m_token_available"] in (True, False, None)
    assert isinstance(body["hub"]["api_url"], str)
    assert set(body["services"].keys()) == SERVICES_KEYS
    assert isinstance(body["services"]["discovered_count"], int)
    assert isinstance(body["services"]["services"], list)
    assert set(body["outbox"].keys()) == OUTBOX_KEYS
    assert JWKS_KEYS <= set(body["jwks_cache"].keys())
    assert set(body["config"].keys()) == DETAILED_CONFIG_KEYS
    assert isinstance(body["config"]["is_shared"], bool)
    assert isinstance(body["config"]["debug"], bool)
    _parse_iso(body["timestamp"])
    # status cohérent avec hub.connected
    expected = "healthy" if body["hub"]["connected"] else "degraded"
    assert body["status"] == expected


def test_health_hub_jwks_shape(anon_client):
    response = anon_client.get("/api/health/hub/jwks")
    assert response.status_code == 200
    assert JWKS_KEYS <= set(response.json().keys())


# ---------------------------------------------------------------------------
# /api/version — public, 4 champs socle
# ---------------------------------------------------------------------------


def test_version_shape_4_champs(anon_client):
    response = anon_client.get("/api/version")
    assert response.status_code == 200
    body = response.json()
    assert set(body.keys()) == VERSION_KEYS
    assert isinstance(body["version"], str) and body["version"]
    assert isinstance(body["socle_version"], str) and body["socle_version"]
    assert isinstance(body["app"], str) and body["app"]
    assert isinstance(body["name"], str) and body["name"]


# ---------------------------------------------------------------------------
# /api/config — public, 5 champs
# ---------------------------------------------------------------------------


def test_config_shape_5_champs(anon_client):
    response = anon_client.get("/api/config")
    assert response.status_code == 200
    body = response.json()
    assert set(body.keys()) == CONFIG_KEYS
    for key in CONFIG_KEYS:
        assert isinstance(body[key], str) and body[key], f"{key} non vide"


# ---------------------------------------------------------------------------
# /api/me — 3 champs (UserInfo)
# ---------------------------------------------------------------------------


def test_me_shape_3_champs(admin_client):
    response = admin_client.get("/api/me")
    assert response.status_code == 200
    body = response.json()
    assert set(body.keys()) == ME_KEYS
    assert isinstance(body["username"], str) and body["username"]
    assert isinstance(body["app_role"], str) and body["app_role"]
    assert body["is_service_account"] is False


# ---------------------------------------------------------------------------
# Endpoints de rôles — shapes exactes core.py:174-218
# ---------------------------------------------------------------------------


def test_public_endpoint_shape(anon_client):
    response = anon_client.get("/api/public")
    assert response.status_code == 200
    assert response.json() == {
        "message": "Cet endpoint est accessible à tous",
        "authenticated": False,
    }


def test_protected_endpoint_shape(admin_client):
    response = admin_client.get("/api/protected")
    assert response.status_code == 200
    body = response.json()
    assert set(body.keys()) == {"message", "user", "app_role", "token_type"}
    assert body["message"] == "Bienvenue ! Vous êtes authentifié."
    assert body["token_type"] == "user"


# ---------------------------------------------------------------------------
# /api/outbox/stats — admin, shape 6 clés
# ---------------------------------------------------------------------------


def test_outbox_stats_shape_6_cles(admin_client):
    response = admin_client.get("/api/outbox/stats")
    assert response.status_code == 200
    body = response.json()
    assert set(body.keys()) == OUTBOX_KEYS, f"6 clés exactes : {body}"
    for key in ("total", "pending", "in_progress", "delivered", "failed"):
        assert isinstance(body[key], int) and body[key] >= 0, key
    # last_message_at : timestamp ou null (outbox vide)
    assert body["last_message_at"] is None or isinstance(body["last_message_at"], str)
