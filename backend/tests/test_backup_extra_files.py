# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""
Tests du registre register_backup_extra_files — fichiers hors DB/uploads
embarqués dans le ZIP de backup sous extra/<arcname>.

Cas d'usage : état fichier utile hors base et hors storage (ex. exemple-app
/app/storage/coverage_state.json). Le backup générique ne le voyait pas.
"""
import pytest
from unittest.mock import patch, AsyncMock

from hub_socle.routes import backup as backup_module

# Chaque test démarre avec un registre vide (isolation totale).
@pytest.fixture(autouse=True)
def _clean_registry():
    backup_module._extra_backup_files.clear()
    yield
    backup_module._extra_backup_files.clear()


class TestRegisterBackupExtraFiles:
    def test_normalizes_entries_with_required_default_false(self):
        backup_module.register_backup_extra_files([
            {"path": "/app/storage/coverage_state.json", "arcname": "coverage_state.json"},
            {"path": "/app/storage/other.json", "arcname": "other.json", "required": True},
        ])
        assert backup_module._extra_backup_files == [
            {"path": "/app/storage/coverage_state.json", "arcname": "coverage_state.json", "required": False},
            {"path": "/app/storage/other.json", "arcname": "other.json", "required": True},
        ]

    def test_rejects_traversal_arcname(self):
        with pytest.raises(ValueError):
            backup_module.register_backup_extra_files(
                [{"path": "/x", "arcname": "../escape"}]
            )

    def test_rejects_duplicate_arcname(self):
        backup_module.register_backup_extra_files([{"path": "/a", "arcname": "same.json"}])
        with pytest.raises(ValueError):
            backup_module.register_backup_extra_files([{"path": "/b", "arcname": "same.json"}])

    def test_rejects_entry_without_path(self):
        with pytest.raises(ValueError):
            backup_module.register_backup_extra_files([{"arcname": "x.json"}])

    def test_public_export_from_package(self):
        from hub_socle import register_backup_extra_files  # noqa: F401


# ============================================================
# Task 2 — extras streamés dans le ZIP, metadata, estimate
# ============================================================

import json
import zipfile

from hub_socle.routes.backup import _build_backup_zip_sync


@pytest.fixture
def storage_mock(tmp_path):
    """Storage réel adossé à un tmp dir, patché dans routes.backup."""
    from hub_socle.storage import StorageManager
    real = StorageManager(base_path=str(tmp_path / "uploads"))
    with patch("hub_socle.routes.backup.storage_manager") as mock:
        mock.base_path = real.base_path
        mock.resolve_path = real.resolve_path
        mock.import_file = AsyncMock(side_effect=real.import_file)
        mock.get_storage_stats = AsyncMock(return_value={
            "total_files": 0, "total_size": 0, "total_size_human": "0 B",
            "by_category": {}, "by_mime_type": {}, "by_owner": {},
        })
        yield mock


class TestZipBuilderExtras:
    async def test_build_zip_streams_extra_file(self, tmp_path):
        data_json = tmp_path / "data.json"
        data_json.write_text(json.dumps({"metadata": {}, "data": {}}))
        extra = tmp_path / "coverage_state.json"
        extra.write_text('{"active": "normandie"}')

        zip_path = tmp_path / "out.zip"
        files_added, extras_added = _build_backup_zip_sync(
            str(zip_path), str(data_json), [],
            lambda rel: None,
            extra_files=[{"path": str(extra), "arcname": "coverage_state.json", "required": False}],
        )
        assert files_added == 0
        assert extras_added == 1
        with zipfile.ZipFile(zip_path) as zf:
            assert zf.read("extra/coverage_state.json") == b'{"active": "normandie"}'


class TestCreateBackupExtras:
    async def test_create_backup_includes_extra_and_metadata(self, admin_client, storage_mock, tmp_path):
        extra = tmp_path / "coverage_state.json"
        extra.write_text('{"active": "normandie"}')
        backup_module.register_backup_extra_files(
            [{"path": str(extra), "arcname": "coverage_state.json", "required": False}])

        response = await admin_client.post("/api/admin/backup")
        assert response.status_code == 200
        meta = response.json()["metadata"]
        assert meta["extra_files_count"] == 1

        # Le ZIP stocké contient bien l'extra.
        zips = list(storage_mock.base_path.glob("_system/backups/*.zip"))
        assert len(zips) == 1
        with zipfile.ZipFile(zips[0]) as zf:
            assert zf.read("extra/coverage_state.json") == b'{"active": "normandie"}'

    async def test_create_backup_fails_fast_on_missing_required_extra(self, admin_client, storage_mock):
        backup_module.register_backup_extra_files(
            [{"path": "/nonexistent/missing.json", "arcname": "missing.json", "required": True}])

        response = await admin_client.post("/api/admin/backup")
        assert response.status_code == 500
        # Aucun ZIP stocké : échec AVANT écriture du backup.
        assert list(storage_mock.base_path.glob("_system/backups/*.zip")) == []

    async def test_create_backup_skips_missing_optional_extra(self, admin_client, storage_mock):
        backup_module.register_backup_extra_files(
            [{"path": "/nonexistent/missing.json", "arcname": "missing.json", "required": False}])

        response = await admin_client.post("/api/admin/backup")
        assert response.status_code == 200
        assert response.json()["metadata"]["extra_files_count"] == 0


class TestEstimateExtras:
    async def test_estimate_lists_extra_files(self, admin_client, storage_mock, tmp_path):
        extra = tmp_path / "coverage_state.json"
        extra.write_text('{"active": "normandie"}')
        backup_module.register_backup_extra_files(
            [{"path": str(extra), "arcname": "coverage_state.json", "required": False}])
        backup_module.register_backup_extra_files(
            [{"path": "/nonexistent/missing.json", "arcname": "missing.json", "required": False}])

        response = await admin_client.get("/api/admin/backup/estimate")
        assert response.status_code == 200
        extras = response.json()["extra_files"]
        by_name = {e["arcname"]: e for e in extras}
        assert by_name["coverage_state.json"]["exists"] is True
        assert by_name["coverage_state.json"]["size_bytes"] == len('{"active": "normandie"}')
        assert by_name["missing.json"]["exists"] is False


# ============================================================
# Task 3 — restore : réécriture des extras (atomic, warnings)
# ============================================================

import io as _io

from hub_socle.config import get_settings


def _stored_backup_zip(storage_mock) -> bytes:
    zips = list(storage_mock.base_path.glob("_system/backups/*.zip"))
    assert len(zips) == 1
    return zips[0].read_bytes()


class TestRestoreExtras:
    async def test_restore_rewrites_extra_files(self, admin_client, storage_mock, tmp_path):
        extra = tmp_path / "coverage_state.json"
        extra.write_text('{"active": "normandie"}')
        backup_module.register_backup_extra_files(
            [{"path": str(extra), "arcname": "coverage_state.json", "required": False}])

        create_resp = await admin_client.post("/api/admin/backup")
        assert create_resp.status_code == 200
        zip_bytes = _stored_backup_zip(storage_mock)

        # Le fichier disparaît (crash disque, reinstall…) puis le restore le réécrit.
        extra.unlink()
        response = await admin_client.post(
            "/api/admin/restore",
            files={"file": ("backup.zip", zip_bytes, "application/zip")},
            data={"clear_existing": "false"},
        )
        assert response.status_code == 200
        body = response.json()
        assert body["extra_files_restored"] == 1
        assert extra.read_text() == '{"active": "normandie"}'

    async def test_restore_unwritable_extra_path_is_warning(self, admin_client, storage_mock, tmp_path):
        extra_dir = tmp_path / "state"
        extra_dir.mkdir()
        extra = extra_dir / "impossible.json"
        extra.write_text('{"active": "normandie"}')
        backup_module.register_backup_extra_files(
            [{"path": str(extra), "arcname": "impossible.json", "required": False}])

        create_resp = await admin_client.post("/api/admin/backup")
        assert create_resp.status_code == 200
        zip_bytes = _stored_backup_zip(storage_mock)

        # Le parent du path devient un FICHIER : mkdir(parents) échouera au restore.
        extra.unlink()
        extra_dir.rmdir()
        extra_dir.write_text("un fichier occupe la place du dossier")

        response = await admin_client.post(
            "/api/admin/restore",
            files={"file": ("backup.zip", zip_bytes, "application/zip")},
            data={"clear_existing": "false"},
        )
        assert response.status_code == 200
        body = response.json()
        assert body["extra_files_restored"] == 0
        assert any("impossible.json" in w for w in body["warnings"])

    async def test_restore_extra_unknown_arcname_is_warning(self, admin_client, storage_mock):
        settings = get_settings()
        payload = {"metadata": {"format_version": "3.0", "app_slug": settings.APP_SLUG}, "data": {}}
        buf = _io.BytesIO()
        with zipfile.ZipFile(buf, "w", zipfile.ZIP_DEFLATED) as zf:
            zf.writestr("data.json", json.dumps(payload))
            zf.writestr("extra/ghost.txt", "orphan")
        buf.seek(0)

        response = await admin_client.post(
            "/api/admin/restore",
            files={"file": ("backup.zip", buf.getvalue(), "application/zip")},
            data={"clear_existing": "false"},
        )
        assert response.status_code == 200
        body = response.json()
        assert body["extra_files_restored"] == 0
        assert any("ghost.txt" in w for w in body["warnings"])
