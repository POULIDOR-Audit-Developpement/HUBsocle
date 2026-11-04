# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""Tests de l'ordre topologique et de l'isolation par SAVEPOINT du restore générique.

Bugs réels corrigés localement (app-exemple 06/09/2026, app-exemple-e 24/10/2026),
portés au socle (2.29.0) :
- Le backup liste ses tables par ordre alphabétique ; une FK non-deferrable
  vers une table suivante → ForeignKeyViolationError, transaction empoisonnée,
  « 12 tables, 0 importés » renvoyé en 200. Fix : ordre topologique à l'import,
  savepoint par table.
- clear_existing : les DELETE tournaient en ordre alphabétique SANS savepoint ;
  un parent supprimé avant ses enfants violait la FK et — sur PostgreSQL —
  abortait TOUTE la transaction (échec avalé en warnings mais « current
  transaction is aborted » sur l'import → 500 sans explication). Fix : ordre
  topologique INVERSE + savepoint par DELETE.
"""
import io
import json
import zipfile

import pytest

from hub_socle.routes.backup import _topological_table_order
from hub_socle.config import get_settings


class TestTopologicalTableOrder:
    """Tri topologique des tables selon les dépendances FK."""

    def test_respects_fk_dependencies(self):
        deps = {
            "items_groups": {"items_groups_mails"},
            "items_groups_mails": set(),
            "items_users": set(),
        }
        order = _topological_table_order(list(deps), deps)
        assert order.index("items_groups_mails") < order.index("items_groups")
        assert set(order) == set(deps.keys())

    def test_chain_ordering(self):
        deps = {"c": {"b"}, "b": {"a"}, "a": set()}
        order = _topological_table_order(["c", "b", "a"], deps)
        assert order == ["a", "b", "c"]

    def test_self_reference_ignored(self):
        """Une auto-référence (parent_id) ne doit pas bloquer le tri."""
        deps = {"t": {"t"}}
        assert _topological_table_order(["t"], deps) == ["t"]

    def test_cycle_fallback_keeps_all_tables(self):
        """Cycle non résoluble : les tables restent toutes dans l'ordre final
        (les savepoints isoleront les échecs éventuels)."""
        deps = {"a": {"b"}, "b": {"a"}, "c": set()}
        order = _topological_table_order(["a", "b", "c"], deps)
        assert sorted(order) == ["a", "b", "c"]
        assert order[0] == "c"  # sans dépendance → d'abord


class TestClearExistingDeleteOrder:
    """Suppression clear_existing : enfants d'abord (ordre topologique inverse).

    Bug réel (app-exemple-e, 24/10/2026) : les DELETE tournaient en ordre
    alphabétique ; `items_exemple` (parent) passait avant `items_exemple_detail` (enfant)
    → ForeignKeyViolationError avalée dans warnings, mais la transaction
    PostgreSQL restait abortée → l'introspection FK suivante échouait en
    « current transaction is aborted », 500 sans explication.
    """

    def test_children_deleted_before_parents(self):
        deps = {
            "items_stock": {"items_exemple", "items_requests", "items_models"},
            "items_requests": {"items_exemple"},
            "items_exemple_detail": {"items_exemple", "items_tags"},
            "items_models": {"items_brands"},
            "items_exemple": set(),
            "items_tags": set(),
            "items_brands": set(),
        }
        tables = sorted(deps)  # ordre alphabétique, comme l'ancien code
        delete_order = list(reversed(_topological_table_order(tables, deps)))
        # Aucun parent ne doit être supprimé avant l'un de ses enfants
        for child, referenced in deps.items():
            for parent in referenced:
                assert delete_order.index(child) < delete_order.index(parent), (
                    f"{parent} (parent) supprimé avant {child} (enfant)"
                )


class TestClearExistingTransactionSafety:
    """La phase clear doit itérer en topologique inversé AVEC savepoint par
    DELETE — sinon un échec de DELETE aborte la transaction PostgreSQL
    entière (bug 24/10/2026, invisible sur SQLite en tests → on teste le
    comportement via les ordres d'appel, dialecte-agnostique)."""

    @pytest.mark.asyncio
    async def test_clear_deletes_children_first_with_savepoints(
        self, admin_client, monkeypatch, tmp_path
    ):
        from unittest.mock import AsyncMock, MagicMock, patch

        import hub_socle.routes.backup as backup_mod

        deps = {
            "items_exemple_detail": {"items_exemple"},
            "items_exemple": set(),
            "items": set(),
        }
        # _get_fk_dependencies : enfants → parents connus
        async def fake_fk_deps(db):
            return deps

        # Capture des DELETE et des savepoints émis pendant la phase clear
        delete_order: list[str] = []
        savepoint_events: list[str] = []

        class FakeSavepoint:
            def __init__(self, tag):
                self.tag = tag

            async def commit(self):
                savepoint_events.append(f"commit:{self.tag}")

            async def rollback(self):
                savepoint_events.append(f"rollback:{self.tag}")

        original_execute = backup_mod.text

        async def fake_execute(query, *a, **kw):
            q = str(query)
            if q.upper().startswith("DELETE"):
                delete_order.append(q)
            return MagicMock()

        fake_db = MagicMock()
        fake_db.get_bind.return_value.dialect.name = "sqlite"
        fake_db.execute = AsyncMock(side_effect=fake_execute)
        fake_db.flush = AsyncMock()
        fake_db.rollback = AsyncMock()
        fake_db.commit = AsyncMock()

        async def fake_begin_nested():
            savepoint_events.append("begin")
            return FakeSavepoint(f"sp{len(savepoint_events)}")

        fake_db.begin_nested = fake_begin_nested

        # Backup minimal : 2 tables existantes (le clear vire items + items_exemple_detail
        # + items_exemple selon les tables existantes du backup)
        backup_data = {
            "metadata": {
                "backup_id": "t-clear",
                "app_slug": get_settings().APP_SLUG,
                "app_version": "1.0.0",
                "created_at": "2026-10-30T10:00:00",
                "created_by": "admin",
            },
            "data": {
                "items_exemple_detail": [],
                "items_exemple": [],
                "items": [],
            },
        }
        zip_buffer = io.BytesIO()
        with zipfile.ZipFile(zip_buffer, "w", zipfile.ZIP_DEFLATED) as zf:
            zf.writestr("data.json", json.dumps(backup_data))
        zip_bytes = zip_buffer.getvalue()

        # Tables « existantes » : les 3 du backup + on force deps connues
        async def fake_all_tables(db):
            return ["items", "items_exemple_detail", "items_exemple"]

        async def fake_table_columns(db, t):
            return []

        with patch.object(backup_mod, "_get_fk_dependencies", fake_fk_deps), \
             patch.object(backup_mod, "_get_all_tables", fake_all_tables), \
             patch.object(backup_mod, "_get_table_columns", fake_table_columns), \
             patch.object(backup_mod, "_get_primary_key_columns", AsyncMock(return_value=[])), \
             patch.object(backup_mod.storage_manager, "base_path", str(tmp_path)):
            # Empêcher l'écriture réelle du tmp file : on patch l'upload stream
            fake_file = MagicMock()
            fake_file.read = AsyncMock(return_value=b"")

            from fastapi import HTTPException

            class FakeUpload:
                async def read(self, n):
                    return zip_bytes if not getattr(FakeUpload, "_done", False) else b""
                    # (stream complet au 1er appel)

            try:
                FakeUpload._done = False
                upload = MagicMock()
                upload.read = AsyncMock(
                    side_effect=lambda n=8 * 1024 * 1024: (b"" if FakeUpload._done else zip_bytes)
                )
                # marquer consommé après 1er appel
                async def read_once(n):
                    if FakeUpload._done:
                        return b""
                    FakeUpload._done = True
                    return zip_bytes
                upload.read = read_once

                from hub_socle.auth import TokenPayload

                await backup_mod.restore_backup(
                    file=upload,
                    clear_existing="true",
                    db=fake_db,
                    user=TokenPayload(
                        sub="admin", apps={get_settings().APP_SLUG: "admin"},
                        token_type="user", exp=9999999999, iat=1, jti="t",
                    ),
                )
            except HTTPException:
                pass  # les erreurs post-clear ne nous intéressent pas ici

        # 🎯 Les DELETE de la phase clear : enfants AVANT parents
        tables_deleted = [d.split('"')[1] for d in delete_order]
        assert tables_deleted, "aucun DELETE émis pendant la phase clear"
        assert tables_deleted.index("items_exemple_detail") < tables_deleted.index("items_exemple"), (
            f"parent items_exemple supprimé avant son enfant items_exemple_detail : {tables_deleted}"
        )
        # Chaque DELETE est isolé par un savepoint (begin_nested avant commit)
        assert savepoint_events.count("begin") >= len(delete_order), (
            "les DELETE du clear ne sont pas isolés par savepoint"
        )
