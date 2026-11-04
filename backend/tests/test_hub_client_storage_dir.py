# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""
Tests du choix du répertoire storage de hub_client (credentials + locks).

Upstream app-exemple-d (règle « toute extension générique s'upstream au
socle d'abord ») : le fallback historique ne testait que mkdir() — un
répertoire EXISTANT mais non accessible en écriture passait l'import,
puis le premier open() lâchait PermissionError (cas conteneur :
/app/storage appuser, exécution des tests en root sans
CAP_DAC_OVERRIDE effectif). Le probe doit tester l'écriture RÉELLE
(création d'un fichier temporaire) et retomber sur /tmp sinon.
"""
from pathlib import Path

from hub_socle import hub_client


class TestSelectStorageDir:
    """hub_client._select_storage_dir — probe d'écriture réelle."""

    def test_writable_dir_is_kept(self, tmp_path):
        """Répertoire accessible en écriture -> conservé tel quel."""
        assert hub_client._select_storage_dir(tmp_path) == tmp_path

    def test_unwritable_existing_dir_falls_back_to_tmp(
        self, tmp_path, monkeypatch
    ):
        """Répertoire EXISTANT mais non writable -> /tmp (le bug : l'ancien
        check mkdir(exist_ok=True) laissait passer ce cas)."""
        locked = tmp_path / "storage"
        locked.mkdir()
        locked.chmod(0o555)
        try:
            assert hub_client._select_storage_dir(locked) == Path("/tmp")
        finally:
            locked.chmod(0o755)

    def test_uncreatable_dir_falls_back_to_tmp(self, tmp_path):
        """Répertoire impossible à créer (parent en lecture seule) -> /tmp."""
        readonly_parent = tmp_path / "parent"
        readonly_parent.mkdir()
        readonly_parent.chmod(0o555)
        try:
            assert (
                hub_client._select_storage_dir(readonly_parent / "storage")
                == Path("/tmp")
            )
        finally:
            readonly_parent.chmod(0o755)
