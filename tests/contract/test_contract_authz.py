# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)
"""Contrat authz — 401 sans token, 401 token invalide, 403 rôle
insuffisant, hiérarchie de rôles, gates admin (shapes exactes).

Messages pinnés depuis hub_socle/auth.py (vérité terrain noir contre
canary-socle) : « Token d'authentification requis » (get_current_user,
auth.py:779), « Rôle insuffisant. Requis: <min>, Actuel: <rôle> »
(role_checker, auth.py:852), « Accès réservé aux service accounts ».
"""

from __future__ import annotations

AUTH_REQUIRED = "Token d'authentification requis"


def test_401_sans_token_message_exact(anon_client):
    """Aucun header Authorization → 401 + WWW-Authenticate (auth.py:777-781)."""
    response = anon_client.get("/api/me")
    assert response.status_code == 401
    assert response.json() == {"detail": AUTH_REQUIRED}
    assert response.headers.get("www-authenticate") == "Bearer"


def test_401_token_invalide(anon_client):
    """Bearer illisible → 401, détail = message de validation (kid
    inconnu / token invalide — dépend de l'état JWKS, shape seule pinnée)."""
    response = anon_client.get(
        "/api/me", headers={"Authorization": "Bearer pas-un-jwt"}
    )
    assert response.status_code == 401
    detail = response.json().get("detail")
    assert isinstance(detail, str) and detail, "détail 401 non vide"
    assert response.headers.get("www-authenticate") == "Bearer"


def test_403_role_insuffisant_admin_only(user_client):
    """Rôle requis absent → 403 shape exacte (auth.py:848-853)."""
    response = user_client.get("/api/admin-only")
    assert response.status_code == 403
    assert response.json() == {
        "detail": "Rôle insuffisant. Requis: admin, Actuel: aucun"
    }


def test_403_role_insuffisant_outbox_stats(user_client):
    response = user_client.get("/api/outbox/stats")
    assert response.status_code == 403
    assert response.json() == {
        "detail": "Rôle insuffisant. Requis: admin, Actuel: aucun"
    }


def test_403_service_only_refuse_utilisateur(admin_client):
    """Un token UTILISATEUR (même admin) ne passe pas service-only."""
    response = admin_client.get("/api/service-only")
    assert response.status_code == 403
    assert response.json() == {"detail": "Accès réservé aux service accounts"}


def test_403_items_post_role_user_requis(user_client):
    """POST /api/items est gated require_role('user') sur LES DEUX
    dialectes items (socle démo ET canari) — même message 403."""
    response = user_client.post("/api/items", json={"title": "x", "name": "x"})
    assert response.status_code == 403
    assert response.json() == {
        "detail": "Rôle insuffisant. Requis: user, Actuel: aucun"
    }


def test_gate_auth_avant_role(admin_client, anon_client):
    """Sans token sur une route gated admin → 401 (auth AVANT rôle)."""
    for path in ("/api/admin-only", "/api/outbox/stats", "/api/migrations"):
        response = anon_client.get(path)
        assert response.status_code == 401, path
        assert response.json() == {"detail": AUTH_REQUIRED}, path


def test_hierarchie_roles_admin(admin_client):
    """admin ≥ viewer/user/manager/admin : les 4 routes répondent 200 avec
    le rôle effectif du token (core.py:192-218)."""
    for path, message in (
        ("/api/viewer-only", "Accès viewer accordé"),
        ("/api/user-only", "Accès user accordé"),
        ("/api/manager-only", "Accès manager accordé"),
        ("/api/admin-only", "Accès admin accordé"),
    ):
        response = admin_client.get(path)
        assert response.status_code == 200, f"{path}: {response.text}"
        body = response.json()
        assert set(body.keys()) == {"message", "user", "role"}, path
        assert body["message"] == message, path
        assert body["role"] == "admin", path


def test_refresh_jwks_gate_admin(anon_client, admin_client):
    """POST /api/health/hub/jwks/refresh : 401 sans token, 200 admin
    (shape wrapper {success, message, previous_status, new_status} —
    vérité terrain identique sur les deux backends)."""
    response = anon_client.post("/api/health/hub/jwks/refresh")
    assert response.status_code == 401
    response = admin_client.post("/api/health/hub/jwks/refresh")
    assert response.status_code == 200
    body = response.json()
    assert body["success"] is True
    assert isinstance(body["message"], str) and body["message"]
    assert set(body.keys()) == {"success", "message", "previous_status", "new_status"}
    assert "jwks_available" in body["new_status"]


def test_migrations_gate_shape(admin_client):
    """GET /api/migrations (admin) : count + liste version/filename/applied_at."""
    response = admin_client.get("/api/migrations")
    assert response.status_code == 200
    body = response.json()
    assert set(body.keys()) == {"count", "migrations"}
    assert isinstance(body["count"], int) and body["count"] >= 1
    for entry in body["migrations"]:
        assert set(entry.keys()) == {"version", "filename", "applied_at"}
