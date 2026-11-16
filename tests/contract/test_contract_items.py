# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)
"""Contrat items — CRUD, pagination, visibilité, cloisonnement owner.

Le contrat est à DEUX dialectes détectés par conftest (fixture
`items_dialect`) :

- **socle** (variante Rust, et toute app ne vidant pas le router démo) :
  hub_socle/routes/items.py + schemas_core.py — PaginatedResponse,
  PUT par champ, visibilité is_public, garde ITEMS_MAX après les
  contraintes pydantic (min 1 / max 255).
- **canari** (canary-socle) : backend/routes/items.py de l'app —
  app_items name-based, require_role('user') sur tout, cloisonnement
  owner strict, garde ITEMS_MAX.

Chaque groupe skip avec un message actionnable sur l'autre dialecte —
divergence STRUCTURELLE du canari (main.py vide le router démo), pas un
défaut de parité (cf. rapport G7).
"""

from __future__ import annotations

import uuid

import pytest


def _unique(prefix: str) -> str:
    return f"{prefix}-{uuid.uuid4().hex[:10]}"


# ===========================================================================
# Dialecte SOCLE — PaginatedResponse / PUT / visibilité
# ===========================================================================


def _create_item(client, title, description=None, is_public=True):
    response = client.post(
        "/api/items",
        json={"title": title, "description": description, "is_public": is_public},
    )
    assert response.status_code == 201, response.text
    return response.json()


def test_list_shape_paginated_response(admin_client, socle_items):
    response = admin_client.get("/api/items", params={"page": 1, "per_page": 5})
    assert response.status_code == 200
    body = response.json()
    assert set(body.keys()) == {"items", "total", "page", "per_page", "pages"}
    assert body["page"] == 1 and body["per_page"] == 5
    assert isinstance(body["total"], int) and body["total"] >= 0
    assert isinstance(body["items"], list)
    expected_pages = (body["total"] + body["per_page"] - 1) // body["per_page"]
    assert body["pages"] == expected_pages, "pages = ceil(total/per_page)"


def test_pagination_math_and_content(admin_client, socle_items):
    marker = _unique("contrat")
    created = [
        _create_item(admin_client, f"{marker} {i}", is_public=True) for i in range(3)
    ]
    seen = []
    page = 1
    while True:
        response = admin_client.get(
            "/api/items", params={"page": page, "per_page": 2}
        )
        assert response.status_code == 200
        body = response.json()
        assert body["page"] == page and body["per_page"] == 2
        assert len(body["items"]) <= 2
        expected_pages = (body["total"] + 1) // 2
        assert body["pages"] == expected_pages
        seen.extend(item["title"] for item in body["items"])
        if page >= body["pages"]:
            break
        page += 1
        assert page <= 50, "boucle de pagination bornée"
    for i in range(3):
        assert f"{marker} {i}" in seen, "les 3 items créés vus à travers les pages"
    # total couvre au moins nos items
    response = admin_client.get("/api/items", params={"page": 1, "per_page": 100})
    assert response.json()["total"] >= 3


def test_query_validation_422_shapes(admin_client, socle_items):
    # page=0 → greater_than_equal (ctx ge=1)
    response = admin_client.get("/api/items", params={"page": 0})
    assert response.status_code == 422
    error = response.json()["detail"][0]
    assert error["type"] == "greater_than_equal"
    assert error["loc"] == ["query", "page"]
    assert error["msg"] == "Input should be greater than or equal to 1"
    assert error["ctx"] == {"ge": 1}

    # per_page=500 → less_than_equal (ctx le=100)
    response = admin_client.get("/api/items", params={"per_page": 500})
    assert response.status_code == 422
    error = response.json()["detail"][0]
    assert error["type"] == "less_than_equal"
    assert error["loc"] == ["query", "per_page"]
    assert error["msg"] == "Input should be less than or equal to 100"
    assert error["ctx"] == {"le": 100}

    # page=abc → int_parsing (input chaîne brute, sans ctx)
    response = admin_client.get("/api/items", params={"page": "abc"})
    assert response.status_code == 422
    error = response.json()["detail"][0]
    assert error["type"] == "int_parsing"
    assert error["loc"] == ["query", "page"]
    assert error["msg"] == (
        "Input should be a valid integer, unable to parse string as an integer"
    )
    assert error["input"] == "abc"

    # Erreurs cumulées, ordre pydantic : page puis per_page
    response = admin_client.get(
        "/api/items", params={"page": 0, "per_page": 500}
    )
    assert response.status_code == 422
    errors = response.json()["detail"]
    assert len(errors) == 2
    assert errors[0]["loc"][1] == "page"
    assert errors[1]["loc"][1] == "per_page"


def test_post_201_item_response_shape(admin_client, socle_items):
    title = _unique("contrat create")
    body = _create_item(admin_client, title, description="contrat", is_public=True)
    assert set(body.keys()) == {
        "id",
        "title",
        "description",
        "is_public",
        "owner",
        "created_at",
        "updated_at",
    }
    assert isinstance(body["id"], int)
    assert body["title"] == title
    assert body["description"] == "contrat"
    assert body["is_public"] is True
    assert isinstance(body["owner"], str) and body["owner"]
    # GET ensuite → identique (commit visible immédiatement, §3 REFERENCE)
    fetched = admin_client.get(f"/api/items/{body['id']}")
    assert fetched.status_code == 200
    assert fetched.json() == body


def test_title_pydantic_then_items_max_garde(admin_client, socle_items):
    """Ordre Python : contraintes pydantic (min 1 / max 255, 422 array
    shape v2) PUIS garde métier ITEMS_MAX (422 string)."""
    # "" → string_too_short
    response = admin_client.post("/api/items", json={"title": ""})
    assert response.status_code == 422
    error = response.json()["detail"][0]
    assert error["type"] == "string_too_short"
    assert error["loc"] == ["body", "title"]
    assert error["msg"] == "String should have at least 1 character"
    assert error["ctx"] == {"min_length": 1}

    # 256 chars → string_too_long (AVANT la garde 120)
    response = admin_client.post("/api/items", json={"title": "x" * 256})
    assert response.status_code == 422
    error = response.json()["detail"][0]
    assert error["type"] == "string_too_long"
    assert error["ctx"] == {"max_length": 255}

    # 121..255 chars → garde métier ITEMS_MAX_NAME_LENGTH (422 string)
    response = admin_client.post("/api/items", json={"title": "x" * 121})
    assert response.status_code == 422
    detail = response.json()["detail"]
    assert isinstance(detail, str) and "Nom trop long" in detail, detail
    assert "121 caractères" in detail


def test_get_unknown_and_non_numeric_id(admin_client, anon_client, socle_items):
    response = admin_client.get("/api/items/99999999")
    assert response.status_code == 404
    assert response.json() == {"detail": "Item non trouvé"}

    # id de path non numérique → 422 pydantic int_parsing (FastAPI
    # `item_id: int`), JAMAIS un 404 (divergence arbitrée G7).
    response = anon_client.get("/api/items/abc")
    assert response.status_code == 422
    error = response.json()["detail"][0]
    assert error["type"] == "int_parsing"
    assert error["loc"] == ["path", "item_id"]
    assert error["msg"] == (
        "Input should be a valid integer, unable to parse string as an integer"
    )
    assert error["input"] == "abc"


def test_visibilite_privee_401_anon_403_autrui(
    admin_client, anon_client, user_client, socle_items
):
    title = _unique("contrat prive")
    body = _create_item(admin_client, title, description=None, is_public=False)
    item_id = body["id"]

    # Anonyme : invisible en liste ET 401 au détail (auth.py / items.py:117).
    listing = anon_client.get("/api/items", params={"page": 1, "per_page": 100})
    assert listing.status_code == 200
    titles = [item["title"] for item in listing.json()["items"]]
    assert title not in titles, "un item privé n'apparaît pas en anonyme"
    response = anon_client.get(f"/api/items/{item_id}")
    assert response.status_code == 401
    assert response.json() == {"detail": "Authentification requise"}

    # Authentifié non-owner : 403 « Accès non autorisé » (items.py:121).
    response = user_client.get(f"/api/items/{item_id}")
    assert response.status_code == 403
    assert response.json() == {"detail": "Accès non autorisé"}

    # Owner : 200.
    response = admin_client.get(f"/api/items/{item_id}")
    assert response.status_code == 200


def test_put_null_par_champ_et_noop_updated_at(admin_client, socle_items):
    body = _create_item(
        admin_client, _unique("contrat put"), description="init", is_public=True
    )
    item_id = body["id"]
    uri = f"/api/items/{item_id}"

    # null explicite → NULL ; champ absent → conservé.
    response = admin_client.put(uri, json={"description": None})
    assert response.status_code == 200
    assert response.json()["description"] is None
    assert response.json()["title"] == body["title"]
    # Cet UPDATE légitime a bump updated_at — référence pour la suite.
    updated_after_null = response.json()["updated_at"]
    assert updated_after_null != body["updated_at"]

    # PUT valeurs identiques → updated_at INTACT (parité SQLAlchemy :
    # setattr identique n'est pas dirty — ledger G7 « PUT no-op »).
    unchanged = admin_client.put(
        uri,
        json={"title": body["title"], "is_public": body["is_public"]},
    )
    assert unchanged.status_code == 200
    assert unchanged.json()["updated_at"] == updated_after_null

    # PUT vide → item inchangé.
    response = admin_client.put(uri, json={})
    assert response.status_code == 200
    assert response.json()["updated_at"] == updated_after_null

    # PUT réel → updated_at bouge.
    response = admin_client.put(uri, json={"title": _unique("contrat put2")})
    assert response.status_code == 200
    assert response.json()["updated_at"] != body["updated_at"]

    # is_public par champ.
    response = admin_client.put(uri, json={"is_public": False})
    assert response.status_code == 200
    assert response.json()["is_public"] is False


def test_put_403_autrui_message(admin_client, user_client, socle_items):
    body = _create_item(admin_client, _unique("contrat put own"), is_public=False)
    response = user_client.put(
        f"/api/items/{body['id']}", json={"title": "pirate"}
    )
    assert response.status_code == 403
    detail = response.json()["detail"]
    if "Rôle insuffisant" in detail:
        # Token CONTRACT_USER_TOKEN sans rôle : le gate require_role('user')
        # répond AVANT l'ownership (même ordre FastAPI côté Python) — le
        # message ownership n'est pas exécutable avec ce token.
        pytest.skip(
            f"CONTRACT_USER_TOKEN sans rôle sur l'app ({detail}) — le 403 "
            "ownership (« Seul le propriétaire peut modifier ») requiert un "
            "token AVEC rôle user, non-propriétaire."
        )
    assert detail == "Seul le propriétaire peut modifier"


def test_delete_puis_404_shape(admin_client, socle_items):
    body = _create_item(admin_client, _unique("contrat del"), is_public=True)
    item_id = body["id"]
    response = admin_client.delete(f"/api/items/{item_id}")
    assert response.status_code == 200
    assert response.json() == {
        "message": "Item supprimé",
        "detail": f"Item #{item_id} supprimé avec succès",
    }
    response = admin_client.get(f"/api/items/{item_id}")
    assert response.status_code == 404
    assert response.json() == {"detail": "Item non trouvé"}


# ===========================================================================
# Dialecte CANARI — app_items name-based (canary-socle)
# ===========================================================================


def test_canari_post_201_shape(admin_client, canari_items):
    name = _unique("contrat canari")
    response = admin_client.post("/api/items", json={"name": name})
    assert response.status_code == 201
    body = response.json()
    assert set(body.keys()) == {"id", "name", "owner", "created_at"}
    assert isinstance(body["id"], str) and body["id"]  # uuid4
    assert body["name"] == name
    assert isinstance(body["owner"], str) and body["owner"]


def test_canari_garde_items_max(admin_client, canari_items):
    # 121 chars → garde métier (422 string « Nom trop long »).
    response = admin_client.post("/api/items", json={"name": "x" * 121})
    assert response.status_code == 422
    detail = response.json()["detail"]
    assert isinstance(detail, str) and "Nom trop long" in detail, detail
    assert "121 caractères" in detail
    # "" → pydantic string_too_short (min_length=1, loc body/name).
    response = admin_client.post("/api/items", json={"name": ""})
    assert response.status_code == 422
    error = response.json()["detail"][0]
    assert error["type"] == "string_too_short"
    assert error["loc"] == ["body", "name"]


def test_canari_liste_et_cloisonnement_owner(
    admin_client, anon_client, user_client, canari_items
):
    name = _unique("contrat canari clois")
    created = admin_client.post("/api/items", json={"name": name}).json()

    # Owner : l'item est dans SA liste (array nue, pas de pagination).
    listing = admin_client.get("/api/items")
    assert listing.status_code == 200
    assert isinstance(listing.json(), list)
    assert any(item["id"] == created["id"] for item in listing.json())

    # Anonyme : 401 (require_role('user') sur tout le canari).
    response = anon_client.get("/api/items")
    assert response.status_code == 401
    assert response.json() == {"detail": "Token d'authentification requis"}

    # Autre utilisateur : liste SANS l'item d'autrui + 403 au détail —
    # requiert un 2e user AVEC rôle user (le gate rôle répond avant le
    # cloisonnement, côté Python comme côté Rust).
    other = user_client.get("/api/items")
    if other.status_code == 403 and "Rôle insuffisant" in other.json().get("detail", ""):
        pytest.skip(
            "CONTRACT_USER_TOKEN sans rôle sur l'app — le cloisonnement "
            "inter-owner requiert un 2e utilisateur AVEC le rôle user "
            "(pattern banc : assignation /api/users/{id}/apps)."
        )
    assert other.status_code == 200
    assert all(item["id"] != created["id"] for item in other.json())
    response = user_client.get(f"/api/items/{created['id']}")
    assert response.status_code == 403
    assert response.json() == {"detail": "Action réservée au propriétaire"}


def test_canari_unknown_404(admin_client, canari_items):
    response = admin_client.get("/api/items/00000000-0000-0000-0000-000000000000")
    assert response.status_code == 404
    assert response.json() == {"detail": "Item introuvable"}


def test_canari_delete_puis_404(admin_client, canari_items):
    name = _unique("contrat canari del")
    created = admin_client.post("/api/items", json={"name": name}).json()
    response = admin_client.delete(f"/api/items/{created['id']}")
    assert response.status_code == 200
    assert response.json() == {"message": "Item supprimé"}
    response = admin_client.get(f"/api/items/{created['id']}")
    assert response.status_code == 404
    assert response.json() == {"detail": "Item introuvable"}
