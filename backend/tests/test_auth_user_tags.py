# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""
Tests de l'exposition des claims JWT `tags` / `tags_primary` dans le socle.

Le Hub (HUB_base) émet ces claims SEULEMENT si non vides : les tokens
anciens n'ont pas ces clés. Le socle doit donc les lire de façon
TOLÉRANTE — claim absent ou type inattendu → None, jamais d'erreur
(backward compatible, cf. spec refonte préférences §7).
"""
import jwt
import pytest
from unittest.mock import MagicMock, patch

from cryptography.hazmat.primitives.asymmetric import rsa
from cryptography.hazmat.primitives import serialization

from hub_socle.auth import get_current_user, get_current_user_tags, hub_auth

KID = "tags-test-kid"

BASE_CLAIMS = {
    "sub": "alice",
    "apps": {"mon-app": "user"},
    "exp": 9999999999,
    "iat": 1000000000,
    "jti": "t1",
    "type": "user",
}


@pytest.fixture(scope="module")
def signing_key():
    """Clé RSA de test (PEM public injecté dans le cache JWKS local)."""
    key = rsa.generate_private_key(public_exponent=65537, key_size=2048)
    pem = key.public_key().public_bytes(
        serialization.Encoding.PEM, serialization.PublicFormat.SubjectPublicKeyInfo
    )
    return key, pem


def mint_token(key, extra_claims: dict | None = None) -> str:
    """Minte un token RS256 dont le kid pointe vers le cache local de test."""
    payload = dict(BASE_CLAIMS)
    payload.update(extra_claims or {})
    return jwt.encode(payload, key, algorithm="RS256", headers={"kid": KID})


def decode_locally(token: str, pem: str):
    """decode_token via le cache JWKS local — aucun appel réseau."""
    with patch.object(hub_auth, "_jwk_client", MagicMock()), \
         patch.object(hub_auth, "_jwks_available", True), \
         patch.object(hub_auth, "_jwks_keys_cache", {KID: pem}):
        return hub_auth.decode_token(token)


class TestDecodeTokenTagsClaims:
    """decode_token expose tags / tags_primary de façon tolérante."""

    async def test_decode_token_with_tags_claims(self, signing_key):
        """Token minté avec tags + tags_primary → champs peuplés exactement."""
        key, pem = signing_key
        tags = {"secteurs": ["Vente", "Logistique"]}
        tags_primary = {"secteurs": "Vente"}
        token = mint_token(key, {"tags": tags, "tags_primary": tags_primary})

        payload = decode_locally(token, pem)

        assert payload.tags == {"secteurs": ["Vente", "Logistique"]}
        assert payload.tags_primary == {"secteurs": "Vente"}

    async def test_decode_token_legacy_token_returns_none(self, signing_key):
        """Token ancien sans ces claims → None / None, aucune erreur."""
        key, pem = signing_key
        token = mint_token(key)

        payload = decode_locally(token, pem)

        assert payload.tags is None
        assert payload.tags_primary is None

    async def test_decode_token_malformed_tags_returns_none(self, signing_key):
        """Claim tags de type inattendu (string) → None, pas de crash."""
        key, pem = signing_key
        token = mint_token(key, {"tags": "junk"})

        payload = decode_locally(token, pem)

        assert payload.tags is None
        assert payload.tags_primary is None

    async def test_decode_token_malformed_tags_primary_returns_none(self, signing_key):
        """Claim tags_primary de type inattendu → None, tags valide conservé."""
        key, pem = signing_key
        tags = {"secteurs": ["Vente"]}
        token = mint_token(key, {"tags": tags, "tags_primary": 42})

        payload = decode_locally(token, pem)

        assert payload.tags == tags
        assert payload.tags_primary is None


class TestGetCurrentUserTagsDependency:
    """La dépendance FastAPI expose le couple (tags, tags_primary)."""

    async def test_dependency_returns_pair(self, signing_key):
        """get_current_user_tags renvoie (tags, tags_primary) du TokenPayload."""
        key, pem = signing_key
        tags = {"secteurs": ["Vente"]}
        tags_primary = {"secteurs": "Vente"}
        token = mint_token(key, {"tags": tags, "tags_primary": tags_primary})
        credentials = MagicMock(scheme="Bearer", credentials=token)

        with patch.object(hub_auth, "_jwk_client", MagicMock()), \
             patch.object(hub_auth, "_jwks_available", True), \
             patch.object(hub_auth, "_jwks_keys_cache", {KID: pem}):
            user = await get_current_user(credentials)
            pair = await get_current_user_tags(user)

        assert pair == (tags, tags_primary)
