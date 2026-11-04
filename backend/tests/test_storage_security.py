# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""
Tests de sécurité du StorageManager socle — confinement des chemins.

Bugs corrigés côté template (2.26.4 → 2.27.0), portés ici (socle 2.28.0) :
- _sanitize_path conservait les points → un owner/category ".." issu d'un
  ZIP de restore traversait hors d'UPLOADS_DIR (écriture avec mkdir).
- delete_file ne vérifiait AUCUN confinement (contrairement à resolve_path)
  → DELETE /api/admin/backup/../../x supprimait hors du storage.
"""
import pytest

from hub_socle.storage import StorageManager


@pytest.fixture
def storage(tmp_path):
    """StorageManager branché sur un répertoire temporaire, avec un fichier
    légitime et un fichier « hors storage » dans le dossier parent."""
    base = tmp_path / "uploads"
    base.mkdir()
    outside = tmp_path / "outside_secret.txt"
    outside.write_text("ne doit pas être supprimé")

    sm = StorageManager(base_path=str(base))

    # Fichier légitime
    import asyncio
    asyncio.get_event_loop().run_until_complete(
        sm.save_bytes(b"legit", "file.txt", owner="alice", category="docs")
    )
    return sm, base, outside


class TestSanitizePath:
    def test_dotdot_is_neutralized(self, storage):
        sm, _, _ = storage
        assert ".." not in sm._sanitize_path("..evil")

    def test_embedded_dotdot_is_neutralized(self, storage):
        sm, _, _ = storage
        assert ".." not in sm._sanitize_path("a..b..c")

    def test_normal_names_unchanged(self, storage):
        sm, _, _ = storage
        assert sm._sanitize_path("alice") == "alice"
        assert sm._sanitize_path("backups-2026") == "backups-2026"


class TestSaveConfinement:
    """Écriture : impossible de sortir du storage via owner/category."""

    async def test_save_bytes_dotdot_owner_rejected(self, storage):
        sm, base, outside = storage
        with pytest.raises(ValueError):
            await sm.save_bytes(b"evil", "evil.txt", owner="..", category="general")
        # Rien n'a été écrit hors du storage
        assert not (base.parent / "evil.txt").exists()

    async def test_save_bytes_dotdot_category_rejected(self, storage):
        sm, base, outside = storage
        with pytest.raises(ValueError):
            await sm.save_bytes(b"evil", "evil.txt", owner="alice", category="..")
        assert not (base.parent / "evil.txt").exists()

    async def test_save_bytes_dotdot_filename_via_zip_rejected(self, storage):
        """Cas restore ZIP : owner extrait d'une entrée 'files/../../x'."""
        sm, base, outside = storage
        with pytest.raises(ValueError):
            await sm.save_bytes(b"evil", "evil.txt", owner="../..", category="general")
        assert not (base.parent / "evil.txt").exists()


class TestDeleteConfinement:
    """Suppression : delete_file respecte le confinement comme resolve_path."""

    async def test_delete_outside_storage_refused(self, storage):
        sm, base, outside = storage
        result = await sm.delete_file("../outside_secret.txt")
        assert result is False
        assert outside.exists(), "le fichier hors storage a été supprimé !"

    async def test_delete_deep_traversal_refused(self, storage):
        sm, base, outside = storage
        result = await sm.delete_file("alice/docs/../../../../../outside_secret.txt")
        assert result is False
        assert outside.exists()

    async def test_delete_legit_file_still_works(self, storage):
        sm, base, outside = storage
        result = await sm.delete_file("alice/docs/file.txt")
        assert result is True
        assert not (base / "alice" / "docs" / "file.txt").exists()
        assert outside.exists()

    async def test_delete_missing_file_returns_false(self, storage):
        sm, base, outside = storage
        assert await sm.delete_file("nobody/nowhere.txt") is False

    # --- save_bytes_at_path (restauration backup à chemin exact — app-exemple) ---

    async def test_save_bytes_at_path_writes_exact_relative_path(self, storage):
        """Bytes écrits au chemin relatif EXACT sous base_path (sous-dossiers compris)."""
        sm, base, _outside = storage
        result = await sm.save_bytes_at_path(b"ORDER_PDF", "orders/sub/order-doc.pdf")
        assert (base / "orders" / "sub" / "order-doc.pdf").read_bytes() == b"ORDER_PDF"
        assert result["relative_path"] == "orders/sub/order-doc.pdf"
        assert result["size"] == 9
        assert result["hash"]

    async def test_save_bytes_at_path_flat(self, storage):
        sm, base, _outside = storage
        await sm.save_bytes_at_path(b"X", "flat.bin")
        assert (base / "flat.bin").read_bytes() == b"X"

    @pytest.mark.parametrize("bad", ["../escape.txt", "/abs/path.txt", "", "a/../../b"])
    async def test_save_bytes_at_path_rejects_traversal(self, storage, bad):
        sm, base, _outside = storage
        with pytest.raises(ValueError):
            await sm.save_bytes_at_path(b"X", bad)
        assert not (base / "escape.txt").exists()
