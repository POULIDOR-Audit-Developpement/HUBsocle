# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""
Tests de `authenticate_websocket` : authentification WebSocket par token en
query param (pas de header Authorization sur un WS navigateur — pattern SSE
du Hub). Porté d'exemple-app (dictée) : contrat 401 absent/invalide, 403 rôle
insuffisant, ValueError fail-closed sur rôle inconnu, succès → payload.
Le token n'est jamais loggé.
"""
import pytest
from fastapi import HTTPException

from hub_socle.auth import TokenPayload, authenticate_websocket
from hub_socle.config import get_settings


def make_payload(app_role: str = "admin") -> TokenPayload:
    """Payload JWT décodé avec un rôle donné sur l'app de test."""
    return TokenPayload(
        sub="testuser",
        apps={get_settings().APP_SLUG: app_role},
        token_type="user",
        exp=9999999999,
        iat=1000000000,
        jti="test-token-id",
    )


async def test_auth_ws_valid_token_returns_payload(mock_hub_auth):
    payload = make_payload("admin")
    mock_hub_auth.decode_token.return_value = payload

    result = await authenticate_websocket("tok", min_role="admin")

    assert result is payload
    mock_hub_auth.decode_token.assert_called_once_with("tok")


async def test_auth_ws_missing_token_401(mock_hub_auth):
    with pytest.raises(HTTPException) as exc:
        await authenticate_websocket(None, min_role="admin")
    assert exc.value.status_code == 401
    mock_hub_auth.decode_token.assert_not_called()


async def test_auth_ws_invalid_token_401(mock_hub_auth):
    # decode_token wrappe déjà les tokens invalides/expirés en 401 :
    # authenticate_websocket doit laisser passer cette 401 telle quelle.
    mock_hub_auth.decode_token.side_effect = HTTPException(
        status_code=401, detail="Token invalide"
    )
    with pytest.raises(HTTPException) as exc:
        await authenticate_websocket("bad", min_role="admin")
    assert exc.value.status_code == 401


async def test_auth_ws_insufficient_role_403(mock_hub_auth):
    mock_hub_auth.decode_token.return_value = make_payload("user")
    with pytest.raises(HTTPException) as exc:
        await authenticate_websocket("tok", min_role="admin")
    assert exc.value.status_code == 403


async def test_auth_ws_unknown_min_role_value_error(mock_hub_auth):
    with pytest.raises(ValueError):
        await authenticate_websocket("tok", min_role="superman")
    mock_hub_auth.decode_token.assert_not_called()
