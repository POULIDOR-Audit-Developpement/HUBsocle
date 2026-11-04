# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""
Ticket get_db race : visibilité immédiate des écritures (commit avant réponse).

Le teardown de get_db (FastAPI ≥ 0.106) s'exécute APRÈS l'envoi de la réponse :
son commit intervient trop tard pour un client automatisé qui enchaîne
écriture → lecture plus vite que le commit (observé en PROD : POST 201 →
PUT immédiat → 404 « ligne pas encore committée »).

La course n'est pas reproductible via ASGI in-process (le teardown de la
dépendance se termine avant la requête suivante). Contrat honnête : appeler
directement la fonction handler (pas via HTTP) avec une session A réelle,
puis lire immédiatement avec une session B indépendante — l'écriture doit être
visible sans attendre aucun teardown.

Les deux sessions proviennent du même engine SQLite FICHIER : des sessions
indépendantes avec de vraies transactions isolées. (SQLite :memory: est
inutilisable ici : StaticPool partage une seule connexion, la session B verrait
les écritures non commitées de A et le test passerait à tort.)
"""
from typing import AsyncGenerator

import pytest
from sqlalchemy import select
from sqlalchemy.ext.asyncio import (
    AsyncSession,
    async_sessionmaker,
    create_async_engine,
)

from hub_socle.auth import TokenPayload
from hub_socle.config import get_settings
from hub_socle.database import Base
from hub_socle.models_core import Item, UserPreference
from hub_socle.routes.items import create_item
from hub_socle.routes.preferences import get_preferences, update_preferences
from hub_socle.schemas_core import ItemCreate, UserPreferenceUpdate


def _token(username: str, app_role: str = "user") -> TokenPayload:
    """TokenPayload stub — identique au helper conftest.create_mock_token."""
    return TokenPayload(
        sub=username,
        apps={get_settings().APP_SLUG: app_role},
        token_type="user",
        exp=9999999999,
        iat=1000000000,
        jti=f"test-token-{username}",
    )


@pytest.fixture
async def session_maker(tmp_path) -> AsyncGenerator[async_sessionmaker, None]:
    """Sessionmaker sur SQLite fichier — sessions indépendantes, transactions isolées.

    Miroir du conftest (async_sessionmaker, expire_on_commit=False) mais sur un
    fichier pour que chaque session ait sa propre connexion.
    """
    engine = create_async_engine(f"sqlite+aiosqlite:///{tmp_path}/visibility.db")
    async with engine.begin() as conn:
        await conn.run_sync(Base.metadata.create_all)
    maker = async_sessionmaker(engine, class_=AsyncSession, expire_on_commit=False)
    yield maker
    await engine.dispose()


async def test_update_preferences_visible_immediately(session_maker):
    """Ticket get_db race : l'écriture du PUT /preferences doit être VISIBLE
    par une autre session dès le retour du handler (sans attendre le teardown)."""
    user = _token("alice")
    prefs_data = UserPreferenceUpdate(theme="dark")

    # 1. Handler appelé directement avec une session A
    async with session_maker() as db_a:
        resp = await update_preferences(prefs_data, user, db_a)
        assert resp.theme == "dark"

    # 2. Lecture avec une session B INDÉPENDANTE, immédiatement
    async with session_maker() as db_b:
        result = await db_b.execute(
            select(UserPreference).where(UserPreference.username == "alice")
        )
        prefs = result.scalar_one_or_none()
        assert prefs is not None, (
            "PUT /preferences invisible par une autre session après le retour "
            "du handler (écriture restée non commitée dans la transaction A)"
        )
        assert prefs.theme == "dark"


async def test_create_item_visible_immediately(session_maker):
    """Ticket get_db race : l'écriture du POST /items doit être VISIBLE par une
    autre session dès le retour du handler (sans attendre le teardown)."""
    user = _token("bob")
    item_data = ItemCreate(title="Course race", description="write→read", is_public=True)

    # 1. Handler appelé directement avec une session A
    async with session_maker() as db_a:
        resp = await create_item(item_data, user, db_a)
        assert resp.id is not None

    # 2. Lecture avec une session B INDÉPENDANTE, immédiatement
    async with session_maker() as db_b:
        result = await db_b.execute(select(Item).where(Item.title == "Course race"))
        item = result.scalar_one_or_none()
        assert item is not None, (
            "POST /items invisible par une autre session après le retour du "
            "handler (écriture restée non commitée dans la transaction A)"
        )
        assert item.owner == "bob"


async def test_get_preferences_lazy_create_visible_immediately(session_maker):
    """Ticket get_db race : le lazy-create de la ligne par défaut dans
    GET /preferences doit aussi être VISIBLE par une autre session."""
    user = _token("carol")

    # 1. Handler appelé directement avec une session A (aucune ligne préexistante)
    async with session_maker() as db_a:
        resp = await get_preferences(user, db_a)
        assert resp.theme == "system"

    # 2. Lecture avec une session B INDÉPENDANTE, immédiatement
    async with session_maker() as db_b:
        result = await db_b.execute(
            select(UserPreference).where(UserPreference.username == "carol")
        )
        prefs = result.scalar_one_or_none()
        assert prefs is not None, (
            "Lazy-create du GET /preferences invisible par une autre session "
            "après le retour du handler"
        )
