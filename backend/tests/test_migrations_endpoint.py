# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""
Tests de l'endpoint admin GET /api/migrations (socle 2.30.7).

Expose le contenu de schema_migrations (version, filename, applied_at) :
visibilité directe de l'état des migrations sur une app fine, notamment
après une montée de version du socle (roll de pins APP_SOCLE_VERSION).
"""
import pytest
from sqlalchemy import text

pytestmark = pytest.mark.asyncio


async def _create_schema_migrations(db_session):
    await db_session.execute(text(
        "CREATE TABLE IF NOT EXISTS schema_migrations ("
        " version VARCHAR(10) PRIMARY KEY,"
        " filename VARCHAR(255) NOT NULL,"
        " applied_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP)"
    ))
    await db_session.commit()


async def _insert_migration(db_session, version, filename):
    await db_session.execute(text(
        "INSERT INTO schema_migrations (version, filename) VALUES (:v, :f)"
    ), {"v": version, "f": filename})
    await db_session.commit()


class TestMigrationsEndpointAuth:
    async def test_requires_auth(self, client):
        """Sans token : 401 (endpoint Admin)."""
        resp = await client.get("/api/migrations")
        assert resp.status_code == 401

    async def test_forbidden_for_viewer(self, viewer_client):
        """Rôle viewer : 403 (réservé admin)."""
        resp = await viewer_client.get("/api/migrations")
        assert resp.status_code == 403


class TestMigrationsEndpointData:
    async def test_lists_applied_migrations(self, admin_client, db_session):
        """Admin : liste les migrations appliquées, triées par version."""
        await _create_schema_migrations(db_session)
        await _insert_migration(db_session, "090", "090_create_outbox.sql")
        await _insert_migration(db_session, "091", "091_outbox_index_target_slug.sql")

        resp = await admin_client.get("/api/migrations")
        assert resp.status_code == 200
        data = resp.json()
        assert data["count"] == 2
        versions = [m["version"] for m in data["migrations"]]
        assert versions == ["090", "091"]
        assert data["migrations"][0]["filename"] == "090_create_outbox.sql"

    async def test_empty_when_no_migration(self, admin_client, db_session):
        """Table présente, aucune migration : count 0, liste vide."""
        await _create_schema_migrations(db_session)

        resp = await admin_client.get("/api/migrations")
        assert resp.status_code == 200
        data = resp.json()
        assert data["count"] == 0
        assert data["migrations"] == []
