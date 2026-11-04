# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""Tests de la discovery hub_data (/api/hub/data/*) — réservée admin.

Régression 2.23.3 : les 3 endpoints utilisaient `async with get_db()` sur la
dépendance FastAPI (async generator, pas un async context manager) →
TypeError → 500 systématique. Le pattern correct est l'injection
`db: AsyncSession = Depends(get_db)` (comme backup.py / items.py).
"""
import pytest
from httpx import AsyncClient


class TestHubDataDiscovery:

    async def test_tables_200(self, admin_client: AsyncClient):
        response = await admin_client.get("/api/hub/data/tables")
        assert response.status_code == 200, response.text
        data = response.json()
        assert isinstance(data.get("tables"), list)
        assert "alembic_version" not in data["tables"]

    async def test_flow_tables_columns_values(self, admin_client: AsyncClient):
        """Flux complet discovery : tables → colonnes → valeurs distinctes."""
        response = await admin_client.get("/api/hub/data/tables")
        tables = response.json()["tables"]
        assert tables, "la DB de test doit contenir au moins une table du socle"

        table = tables[0]
        response = await admin_client.get("/api/hub/data/columns", params={"table": table})
        assert response.status_code == 200, response.text
        columns = response.json()["columns"]
        assert columns, f"la table {table} doit exposer au moins une colonne"

        column = columns[0]
        response = await admin_client.get(
            "/api/hub/data/values", params={"table": table, "column": column})
        assert response.status_code == 200, response.text
        data = response.json()
        assert data["table"] == table
        assert data["column"] == column
        assert isinstance(data["values"], list)
        assert data["count"] == len(data["values"])

    async def test_tables_refuse_non_admin(self, viewer_client: AsyncClient):
        """La garde admin : rôle viewer → 403 (résolue avant le handler)."""
        response = await viewer_client.get("/api/hub/data/tables")
        assert response.status_code == 403

    async def test_columns_table_inconnue_404(self, admin_client: AsyncClient):
        response = await admin_client.get(
            "/api/hub/data/columns", params={"table": "table_qui_nexiste_pas"})
        assert response.status_code == 404

    async def test_values_identifiant_invalide_400(self, admin_client: AsyncClient):
        response = await admin_client.get(
            "/api/hub/data/values", params={"table": "x; DROP TABLE users", "column": "id"})
        assert response.status_code == 400
