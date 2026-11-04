# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""Tests de require_role_or_service + claim roles globaux (port exemple-app).

Extension exemple-app upstreamée (socle 2.29.0) : les endpoints admin qui
doivent aussi être accessibles par d'autres services via M2M utilisent
`require_role_or_service(min_role)` — passe si service account OU rôle app
≥ min_role. Le claim JWT `roles` (rôles globaux) participe à la détection
service (`is_service_account`).
"""
import pytest
from fastapi import HTTPException

from hub_socle.auth import TokenPayload, require_role_or_service
from hub_socle.config import get_settings


SLUG = get_settings().APP_SLUG


def make_token(sub="testuser", app_role="user", token_type="user", roles=None):
    return TokenPayload(
        sub=sub,
        apps={SLUG: app_role} if app_role else {},
        token_type=token_type,
        exp=9999999999,
        iat=1000000000,
        jti="t",
        roles=roles or [],
    )


class TestIsServiceAccount:
    def test_token_type_service(self):
        assert make_token(token_type="service").is_service_account() is True

    def test_roles_claim_service_account(self):
        """Le claim JWT global `roles` portant service_account suffit."""
        assert make_token(app_role="user", roles=["service_account"]).is_service_account() is True

    def test_app_role_service(self):
        assert make_token(app_role="service").is_service_account() is True

    def test_user_is_not_service(self):
        assert make_token(app_role="user").is_service_account() is False


class TestRequireRoleOrService:
    async def test_service_token_passes(self):
        checker = require_role_or_service("admin")
        user = await checker(user=make_token(token_type="service"))
        assert user.sub == "testuser"

    async def test_user_with_role_passes(self):
        checker = require_role_or_service("user")
        user = await checker(user=make_token(app_role="user"))
        assert user.sub == "testuser"

    async def test_user_without_role_403(self):
        checker = require_role_or_service("admin")
        with pytest.raises(HTTPException) as exc_info:
            await checker(user=make_token(app_role="user"))
        assert exc_info.value.status_code == 403

    async def test_unknown_role_fail_closed(self):
        """Une typo de rôle ne doit jamais autoriser tout le monde."""
        with pytest.raises(ValueError):
            require_role_or_service("adminn")

    async def test_roles_claim_does_not_grant_app_role(self):
        """Le claim global `roles` ne remplace pas le rôle app : un user sans
        rôle app mais avec un rôle global métier reste refusé (403)."""
        checker = require_role_or_service("admin")
        with pytest.raises(HTTPException):
            await checker(user=make_token(app_role=None, roles=["admin"]))
