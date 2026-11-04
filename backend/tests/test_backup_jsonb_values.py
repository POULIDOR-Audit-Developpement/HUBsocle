# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""FIX banc 2026-09-13 : restore — les colonnes jsonb/json cassent l'import asyncpg.

`_deserialize_value` reconstruit les dict/list du backup ; asyncpg exige une
chaîne JSON pour les colonnes jsonb/json → DataError
« invalid input for query argument $N: {} (descriptor 'encode' for 'str'
objects doesn't apply to a 'dict' object) » → la ligne est rejetée
(``importés: 0`` rapporté en « succès » par le restore).

Contrat : les valeurs composites (dict/list) destinées au driver sont
sérialisées en JSON (``json.dumps``) ; les scalaires natifs (str, int,
float, bool, None, datetime, date, Decimal, bytes) passent inchangés.
"""
import json
from datetime import datetime, date
from decimal import Decimal
from unittest.mock import AsyncMock, MagicMock, patch

import pytest

from hub_socle.routes.backup import _import_table_data, _normalize_db_value


class TestNormalizeDbValue:
    """Sérialisation des valeurs composites pour le driver asyncpg."""

    def test_dict_serialized_to_json_string(self):
        v = {"theme": "dark", "nested": {"a": 1}}
        out = _normalize_db_value(v)
        assert isinstance(out, str)
        assert json.loads(out) == v

    def test_list_serialized_to_json_string(self):
        out = _normalize_db_value([1, "a", {"b": 2}])
        assert isinstance(out, str)
        assert json.loads(out) == [1, "a", {"b": 2}]

    def test_empty_dict_becomes_json_object_string(self):
        """Le cas réel du banc : `{}` dans app_settings.updated_by."""
        out = _normalize_db_value({})
        assert out == "{}"

    def test_scalars_unchanged(self):
        for v in [None, "texte", "", 42, 3.14, True]:
            assert _normalize_db_value(v) == v

    def test_datetime_unchanged(self):
        dt = datetime(2026, 9, 13, 12, 0, 0)
        assert _normalize_db_value(dt) is dt

    def test_date_decimal_bytes_unchanged(self):
        d = date(2026, 9, 13)
        dec = Decimal("1.5")
        b = b"bytes"
        assert _normalize_db_value(d) is d
        assert _normalize_db_value(dec) is dec
        assert _normalize_db_value(b) is b


class TestImportTableDataSerializesJsonb:
    """Wiring : `_import_table_data` passe des chaînes JSON au driver pour
    les valeurs composites (et non les dict/list bruts)."""

    @pytest.mark.asyncio
    async def test_rows_pass_json_strings_to_driver(self):
        captured = {}

        async def fake_execute(query, params=None):
            captured["query"] = str(query)
            captured["params"] = params
            return MagicMock()

        db = MagicMock()
        db.execute = fake_execute
        db.get_bind.return_value.dialect.name = "postgresql"
        sp = MagicMock()
        sp.commit = AsyncMock()
        sp.rollback = AsyncMock()
        db.begin_nested = AsyncMock(return_value=sp)

        with patch(
            "hub_socle.routes.backup._get_primary_key_columns",
            AsyncMock(return_value=["id"]),
        ), patch(
            "hub_socle.routes.backup._get_table_columns",
            AsyncMock(
                return_value=[
                    {"name": "id"},
                    {"name": "title"},
                    {"name": "payload"},
                ]
            ),
        ):
            stats = await _import_table_data(
                db,
                "items",
                [{"id": 1, "title": "x", "payload": {"theme": "dark"}}],
                clear_existing=True,
            )

        assert stats["imported"] == 1, stats
        params = captured["params"]
        # Le dict a été sérialisé : le driver reçoit une chaîne JSON
        assert isinstance(params["payload"], str)
        assert json.loads(params["payload"]) == {"theme": "dark"}
        # Les scalaires passent inchangés
        assert params["id"] == 1
        assert params["title"] == "x"
