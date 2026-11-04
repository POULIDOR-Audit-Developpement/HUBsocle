# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""
FIX AN-4 (banc 2.23.1) : GET /api/admin/backup/list — tri created_at desc
et métadonnées cohérentes avec celles du create (created_by, checksum,
includes_files) au lieu des placeholders « unknown » / « » / True.
"""
import hashlib
import io
import json
import zipfile
from unittest.mock import AsyncMock, patch

import pytest


def _backup_zip_bytes(backup_id: str, created_at: str, created_by: str = "admin",
                      with_file: bool = False) -> bytes:
    """Construit un ZIP de backup avec les metadata du format 3.0 (cf. create_backup)."""
    backup_data = {
        "metadata": {
            "backup_id": backup_id,
            "app_slug": "test-socle",
            "app_version": "1.0.0",
            "created_at": created_at,
            "created_by": created_by,
            "format_version": "3.0",
            "tables": ["items"],
            "table_stats": {"items": 1},
        },
        "data": {"items": [{"id": 1, "title": "x", "owner": "u", "is_public": True}]},
    }
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w", zipfile.ZIP_DEFLATED) as zf:
        zf.writestr("data.json", json.dumps(backup_data))
        if with_file:
            zf.writestr("files/_system/general/note.txt", "contenu")
    return buf.getvalue()


@pytest.fixture
def backups_on_disk():
    """Deux backups : le plus RÉCENT en premier dans la liste du storage (ordre disque quelconque)."""
    old_zip = _backup_zip_bytes("aaaaaaaa", "2026-09-09T18:39:00+00:00", created_by="admin")
    new_zip = _backup_zip_bytes("bbbbbbbb", "2026-09-11T00:50:00+00:00", created_by="admin")
    # Ordre disque ANTI-chronologique (le plus ancien en premier) :
    # sans tri explicite, la liste rendue serait dans cet ordre (bug AN-4).
    files = [
        {
            "filename": "backup_aaaaaaaa.zip",
            "relative_path": "_system/backups/backup_aaaaaaaa.zip",
            "size": len(old_zip),
            "mime_type": "application/zip",
            "modified_at": "2026-09-09T18:39:10",
        },
        {
            "filename": "backup_bbbbbbbb.zip",
            "relative_path": "_system/backups/backup_bbbbbbbb.zip",
            "size": len(new_zip),
            "mime_type": "application/zip",
            "modified_at": "2026-09-11T00:50:10",
        },
    ]
    contents = {
        "_system/backups/backup_bbbbbbbb.zip": new_zip,
        "_system/backups/backup_aaaaaaaa.zip": old_zip,
    }

    async def _read(path, *args, **kwargs):
        return contents[path]

    return files, AsyncMock(side_effect=_read)


class TestBackupListSortedAndCoherent:
    @pytest.mark.asyncio
    async def test_list_sorted_desc_with_metadata(self, admin_client, backups_on_disk):
        files, read_mock = backups_on_disk
        with patch("hub_socle.routes.backup.storage_manager") as mock_storage:
            mock_storage.list_files = AsyncMock(return_value=files)
            mock_storage.read_file = read_mock

            response = await admin_client.get("/api/admin/backup/list")

        assert response.status_code == 200
        data = response.json()
        assert len(data) == 2

        # Tri created_at desc : le plus récent d'abord (quelle que soit l'ordre disque)
        assert data[0]["backup_id"] == "bbbbbbbb", f"ordre reçu: {[b['backup_id'] for b in data]}"
        assert data[0]["created_at"] == "2026-09-11T00:50:00+00:00"

        # Métadonnées cohérentes avec le create (lues dans data.json du ZIP)
        for entry in data:
            assert entry["created_by"] == "admin", (
                f"created_by={entry['created_by']!r} (placeholder 'unknown' avant fix)"
            )
            assert entry["checksum"], "checksum vide (placeholder avant fix)"
        assert data[0]["checksum"] == hashlib.sha256(
            _backup_zip_bytes("bbbbbbbb", "2026-09-11T00:50:00+00:00", created_by="admin")
        ).hexdigest()
        assert data[1]["checksum"] == hashlib.sha256(
            _backup_zip_bytes("aaaaaaaa", "2026-09-09T18:39:00+00:00", created_by="admin")
        ).hexdigest()

        # includes_files fidèle au contenu du ZIP (pas le True par défaut)
        assert data[0]["includes_files"] is False

    @pytest.mark.asyncio
    async def test_list_includes_files_true_when_zip_has_files(self, admin_client):
        zip_bytes = _backup_zip_bytes(
            "cccccccc", "2026-09-10T12:00:00+00:00", created_by="admin", with_file=True
        )
        files = [
            {
                "filename": "backup_cccccccc.zip",
                "relative_path": "_system/backups/backup_cccccccc.zip",
                "size": len(zip_bytes),
                "mime_type": "application/zip",
                "modified_at": "2026-09-10T12:00:10",
            }
        ]
        with patch("hub_socle.routes.backup.storage_manager") as mock_storage:
            mock_storage.list_files = AsyncMock(return_value=files)
            mock_storage.read_file = AsyncMock(return_value=zip_bytes)

            response = await admin_client.get("/api/admin/backup/list")

        assert response.status_code == 200
        data = response.json()
        assert data[0]["includes_files"] is True
        assert data[0]["total_files"] == 1
        assert data[0]["created_by"] == "admin"

    @pytest.mark.asyncio
    async def test_list_survive_zip_illisible(self, admin_client):
        """Un ZIP illisible ne casse pas la liste (fallback placeholders)."""
        files = [
            {
                "filename": "backup_dddddddd.zip",
                "relative_path": "_system/backups/backup_dddddddd.zip",
                "size": 42,
                "mime_type": "application/zip",
                "modified_at": "2026-09-10T12:00:00",
            }
        ]
        with patch("hub_socle.routes.backup.storage_manager") as mock_storage:
            mock_storage.list_files = AsyncMock(return_value=files)
            mock_storage.read_file = AsyncMock(return_value=b"pas un zip")

            response = await admin_client.get("/api/admin/backup/list")

        assert response.status_code == 200
        data = response.json()
        assert data[0]["backup_id"] == "dddddddd"
        assert data[0]["created_by"] == "unknown"
