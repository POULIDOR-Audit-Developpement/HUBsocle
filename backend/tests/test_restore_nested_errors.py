# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""
FIX AN-7 (banc 2.23.1) : restore — les erreurs nested (par table, ex.
``tables_restored.outbox.errors: 2``) étaient silenciées : réponse 200 avec
``errors: []`` au top-level. Contrat : TOUTE erreur nested est agrégée dans le
top-level ``errors`` + log WARNING ; le restore continue sur le reste
(comportement conservé — seule la surface change).
"""
import io
import json
import zipfile
from unittest.mock import AsyncMock, patch

import pytest


@pytest.fixture
def mock_storage_manager(tmp_path):
    """Storage mocké : le backup de test n'a pas d'entrées files/ → save_bytes jamais appelé.

    base_path doit être un répertoire RÉEL : le restore streamé (2.26.0)
    écrit l'upload dans un tempfile sous storage_manager.base_path.
    """
    uploads = tmp_path / "uploads"
    uploads.mkdir()
    with patch("hub_socle.routes.backup.storage_manager") as mock:
        mock.base_path = uploads
        mock.read_file = AsyncMock(return_value=None)
        mock.save_bytes = AsyncMock(return_value={"filename": "x", "relative_path": "_system/x", "size": 0})
        mock.list_files = AsyncMock(return_value=[])
        yield mock


def _restore_zip(data: dict) -> io.BytesIO:
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w", zipfile.ZIP_DEFLATED) as zf:
        zf.writestr(
            "data.json",
            json.dumps({
                "metadata": {
                    "backup_id": "restore-err-test",
                    "app_slug": "test-socle",
                    "app_version": "1.0.0",
                    "created_at": "2026-09-11T00:00:00+00:00",
                    "created_by": "admin",
                    "format_version": "3.0",
                },
                "data": data,
            }),
        )
    buf.seek(0)
    return buf


class TestRestoreSurfacesNestedErrors:
    @pytest.mark.asyncio
    async def test_nested_row_errors_surface_in_top_level_errors(
        self, admin_client, mock_storage_manager
    ):
        """Une ligne en échec dans une table (NOT NULL violé) doit apparaître
        dans le top-level errors, pendant que la ligne valide de la même
        table et les autres tables continuent d'être restaurées."""
        data = {
            "items": [
                # Ligne valide → importée (le restore continue)
                {"id": 501, "title": "ok", "owner": "restoreuser", "is_public": True},
                # Ligne cassée : title NOT NULL → rejetée par la DB
                {"id": 502, "title": None, "owner": "restoreuser", "is_public": True},
            ],
            "user_preferences": [
                {"id": 501, "username": "restoreuser", "theme": "dark", "language": "fr",
                 "items_per_page": 20, "email_notifications": True},
            ],
        }

        response = await admin_client.post(
            "/api/admin/restore",
            files={"file": ("backup.zip", _restore_zip(data), "application/zip")},
        )

        assert response.status_code == 200
        body = response.json()

        # Le restore continue : la ligne valide + les préférences sont importées
        assert body["tables_restored"]["items"]["imported"] == 1
        assert body["tables_restored"]["user_preferences"]["imported"] == 1

        # SURFACAGE : l'erreur nested n'est plus silenciée
        assert body["tables_restored"]["items"].get("errors") == 1
        assert body["errors"], (
            f"les erreurs nested doivent être agrégées au top-level, reçu: {body['errors']}"
        )
        assert any("items" in e for e in body["errors"]), body["errors"]
