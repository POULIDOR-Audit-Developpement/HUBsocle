# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)
"""Contrat items — dialecte de l'APP GÉNÉRÉE (vérité terrain INITIALISE v2 :
BACKEND_ROUTES_ITEMS / BACKEND_MIGRATION / App.jsx).

UN SEUL dialecte depuis le fix « items dialecte app générée » (la variante
Rust a été réalignée dessus — avant, elle parlait la dialecte démo socle
PaginatedResponse/PUT, d'où le bug utilisateur « s.map is not a function »
sur le frontend canary-rust) :

- table `app_items` name-based (id VARCHAR(36) uuid4) ;
- require_role('user') sur les 4 handlers — 401 sans token = message auth
  hub-client réaligné G7 (« Token d'authentification requis »), 403 rôle
  insuffisant = « Rôle insuffisant. Requis: user, Actuel: <rôle> » ;
- liste = TABLEAU NU, cloisonnement owner TOTAL (pas d'is_public), sans
  pagination ni PUT ;
- garde ITEMS_MAX_NAME_LENGTH (120) → 422 string « Nom trop long : n
  caractères (maximum 120) » ; name vide → 422 pydantic string_too_short ;
- messages byte-exact : « Item introuvable », « Action réservée au
  propriétaire », « Item supprimé ».

La suite est exécutable sur LES DEUX canaris (canary-socle Python et
canary-rust) — ZÉRO skip items (les skips historiques venaient de la
double-dialecte, supprimée).

Tokens requis (cf. conftest.py) : CONTRACT_ADMIN_TOKEN (rôle admin sur
l'app cible), CONTRACT_USER_TOKEN (SANS rôle — tests 403), CONTRACT_USER2_
TOKEN (AVEC rôle user — tests cloisonnement inter-owner).
"""

from __future__ import annotations

import uuid


def _unique(prefix: str) -> str:
    return f"{prefix}-{uuid.uuid4().hex[:10]}"


def _create_item(client, name: str) -> dict:
    response = client.post("/api/items", json={"name": name})
    assert response.status_code == 201, response.text
    return response.json()


# ===========================================================================
# Gates auth (réalignés G7) — 401 sans token, 403 rôle insuffisant
# ===========================================================================


def test_401_sans_token_sur_les_4_endpoints(anon_client):
    """require_role('user') sur TOUT le router items : 401 sans token,
    message auth exact (auth.py, réaligné G7)."""
    nil = "00000000-0000-0000-0000-000000000000"
    cases = [
        ("GET", "/api/items", None),
        ("POST", "/api/items", {"name": "x"}),
        ("GET", f"/api/items/{nil}", None),
        ("DELETE", f"/api/items/{nil}", None),
    ]
    for method, uri, payload in cases:
        kwargs = {"json": payload} if payload is not None else {}
        response = anon_client.request(method, uri, **kwargs)
        assert response.status_code == 401, f"{method} {uri} : {response.text}"
        assert response.json() == {"detail": "Token d'authentification requis"}, (
            f"{method} {uri}"
        )


def test_403_role_user_requis(user_client):
    """Rôle insuffisant (< user) → 403 « Rôle insuffisant. Requis: user,
    Actuel: <rôle> » — le gate répond AVANT tout accès aux données."""
    nil = "00000000-0000-0000-0000-000000000000"
    cases = [
        ("GET", "/api/items", None),
        ("POST", "/api/items", {"name": "x"}),
        ("GET", f"/api/items/{nil}", None),
        ("DELETE", f"/api/items/{nil}", None),
    ]
    for method, uri, payload in cases:
        kwargs = {"json": payload} if payload is not None else {}
        response = user_client.request(method, uri, **kwargs)
        assert response.status_code == 403, f"{method} {uri} : {response.text}"
        detail = response.json()["detail"]
        assert detail.startswith("Rôle insuffisant. Requis: user"), (
            f"{method} {uri} : {detail}"
        )


# ===========================================================================
# CRUD — shape ItemResponse, garde ITEMS_MAX, cloisonnement, delete
# ===========================================================================


def test_post_201_shape(admin_client):
    name = _unique("contrat")
    body = _create_item(admin_client, name)
    assert set(body.keys()) == {"id", "name", "owner", "created_at"}, body
    assert isinstance(body["id"], str) and len(body["id"]) == 36, "id uuid4"
    assert body["name"] == name
    assert isinstance(body["owner"], str) and body["owner"]
    # GET ensuite → identique (commit explicite visible immédiatement, §3
    # REFERENCE-APP-FINE.md).
    fetched = admin_client.get(f"/api/items/{body['id']}")
    assert fetched.status_code == 200
    assert fetched.json() == body


def test_garde_items_max_et_name_vide(admin_client):
    # 121 chars → garde métier (422 string « Nom trop long », byte-exact).
    response = admin_client.post("/api/items", json={"name": "x" * 121})
    assert response.status_code == 422
    detail = response.json()["detail"]
    assert isinstance(detail, str) and "Nom trop long" in detail, detail
    assert "121 caractères" in detail
    assert "(maximum 120)" in detail, "la limite ITEMS_MAX dans le message"

    # "" → Field(min_length=1) → 422 shape pydantic string_too_short.
    response = admin_client.post("/api/items", json={"name": ""})
    assert response.status_code == 422
    error = response.json()["detail"][0]
    assert error["type"] == "string_too_short"
    assert error["loc"] == ["body", "name"]
    assert error["msg"] == "String should have at least 1 character"


def test_liste_tableau_nu_et_cloisonnement_owner(
    admin_client, user2_client
):
    """Liste = tableau nu, cloisonnement owner TOTAL (pas d'is_public) :
    le 2ᵉ utilisateur (rôle user) ne voit ni ne peut lire les items
    d'autrui — 403 « Action réservée au propriétaire » au détail."""
    name_admin = _unique("contrat clois admin")
    created_admin = _create_item(admin_client, name_admin)

    # Admin : l'item est dans SA liste (array nue, pas de pagination).
    listing = admin_client.get("/api/items")
    assert listing.status_code == 200
    assert isinstance(listing.json(), list), "tableau nu (App.jsx : items.map)"
    assert any(item["id"] == created_admin["id"] for item in listing.json())

    # Le 2ᵉ user (rôle user, sub différent) : liste SANS l'item d'autrui.
    other_listing = user2_client.get("/api/items")
    assert other_listing.status_code == 200
    assert isinstance(other_listing.json(), list)
    assert all(
        item["id"] != created_admin["id"] for item in other_listing.json()
    ), "cloisonnement owner total — pas de fuite en liste"

    # Détail d'autrui : 403 byte-exact (_get_owned_item).
    response = user2_client.get(f"/api/items/{created_admin['id']}")
    assert response.status_code == 403
    assert response.json() == {"detail": "Action réservée au propriétaire"}

    # Isolation réciproque : l'item du 2ᵉ user est invisible de l'admin…
    name_owner2 = _unique("contrat clois owner2")
    created_owner2 = _create_item(user2_client, name_owner2)
    admin_names = [
        item["id"] for item in admin_client.get("/api/items").json()
    ]
    assert created_owner2["id"] not in admin_names
    # …mais visible de son propriétaire.
    response = user2_client.get(f"/api/items/{created_owner2['id']}")
    assert response.status_code == 200
    assert response.json()["name"] == name_owner2


def test_unknown_404(admin_client):
    # uuid inexistant ET id non-uuid : item_id est un str côté app — pas de
    # parse, même 404 byte-exact.
    for item_id in [
        "00000000-0000-0000-0000-000000000000",
        "pas-un-uuid",
    ]:
        response = admin_client.get(f"/api/items/{item_id}")
        assert response.status_code == 404, item_id
        assert response.json() == {"detail": "Item introuvable"}


def test_delete_puis_404(admin_client):
    created = _create_item(admin_client, _unique("contrat del"))
    item_id = created["id"]

    # DELETE autrui : 403 (le cloisonnement couvre détail ET delete —
    # même helper _get_owned_item) ; ici l'owner EST l'admin → 200.
    response = admin_client.delete(f"/api/items/{item_id}")
    assert response.status_code == 200
    assert response.json() == {"message": "Item supprimé"}, "message SEUL"

    response = admin_client.get(f"/api/items/{item_id}")
    assert response.status_code == 404
    assert response.json() == {"detail": "Item introuvable"}


def test_delete_autrui_403(admin_client, user2_client):
    created = _create_item(admin_client, _unique("contrat del own"))
    response = user2_client.delete(f"/api/items/{created['id']}")
    assert response.status_code == 403
    assert response.json() == {"detail": "Action réservée au propriétaire"}
    # L'item a survécu.
    response = admin_client.get(f"/api/items/{created['id']}")
    assert response.status_code == 200
