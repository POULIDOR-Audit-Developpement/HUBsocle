"""
Tests du registre register_backup_extra_files — fichiers hors DB/uploads
embarqués dans le ZIP de backup sous extra/<arcname>.

Cas d'usage : état fichier utile hors base et hors storage (ex. Nominatim
/app/storage/coverage_state.json). Le backup générique ne le voyait pas.
"""
import pytest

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
