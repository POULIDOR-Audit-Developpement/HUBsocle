# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""
Tests du système de migrations (hub_socle.database.apply_migrations).

Bugs corrigés côté template (2.26.4 → 2.27.0 et 2.30.2), portés ici
(socle 2.28.0) :
- Une migration à moitié appliquée (un statement en échec avalé) était
  quand même insérée dans schema_migrations → jamais re-jouée, sans aucune
  trace d'erreur fatale. Fix : marquer "appliquée" UNIQUEMENT si tous les
  statements passent ; sinon log ERROR et nouvelle tentative au prochain
  démarrage (les statements valides sont idempotents).
- Split naïf sur ';' : un point-virgule dans une chaîne SQL ('a;b') cassait
  le statement. Fix : split conscient des chaînes quotées.
- Une apostrophe dans un commentaire SQL (« d'ingestion ») ouvrait une
  chaîne fantôme dans le splitter : tous les ';' suivants avalés.

Les tests tournent sur SQLite (mécanique : savepoints + tracking) ; les
migrations de production (PG) sont idempotentes (IF NOT EXISTS / ALTER).
"""
import pytest
from sqlalchemy import text
from sqlalchemy.ext.asyncio import create_async_engine

import hub_socle.database as database
from hub_socle.database import Base

pytestmark = pytest.mark.asyncio


@pytest.fixture
async def migration_engine(tmp_path):
    engine = create_async_engine("sqlite+aiosqlite:///:memory:", echo=False)
    async with engine.begin() as conn:
        await conn.run_sync(Base.metadata.create_all, checkfirst=True)
    yield engine
    await engine.dispose()


@pytest.fixture
def migrations_dir(tmp_path):
    d = tmp_path / "migrations"
    d.mkdir()
    return d


class TestPartialFailureTracking:
    async def test_failed_migration_not_marked_applied(self, migration_engine, migrations_dir):
        (migrations_dir / "901_test_partial.sql").write_text(
            "CREATE TABLE IF NOT EXISTS zz_ok (id INTEGER PRIMARY KEY);\n"
            "INSERT INTO zz_table_inexistante VALUES (1);\n"
        )
        await database.apply_migrations(migrations_dir=migrations_dir, engine=migration_engine)

        async with migration_engine.connect() as conn:
            applied = {row[0] for row in (await conn.execute(
                text("SELECT version FROM schema_migrations")
            )).fetchall()}
        assert "901" not in applied, "migration en échec partiel marquée appliquée !"

    async def test_partial_statements_still_applied(self, migration_engine, migrations_dir):
        """Le statement valide d'une migration partielle est appliqué (savepoint)."""
        (migrations_dir / "901_test_partial.sql").write_text(
            "CREATE TABLE IF NOT EXISTS zz_ok (id INTEGER PRIMARY KEY);\n"
            "INSERT INTO zz_table_inexistante VALUES (1);\n"
        )
        await database.apply_migrations(migrations_dir=migrations_dir, engine=migration_engine)

        async with migration_engine.connect() as conn:
            tables = {row[0] for row in (await conn.execute(
                text("SELECT name FROM sqlite_master WHERE type='table'")
            )).fetchall()}
        assert "zz_ok" in tables

    async def test_failed_migration_retried_on_next_run(self, migration_engine, migrations_dir):
        """Après correction du fichier, la migration est rejouée et marquée."""
        path = migrations_dir / "901_test_partial.sql"
        path.write_text("INSERT INTO zz_table_inexistante VALUES (1);\n")
        await database.apply_migrations(migrations_dir=migrations_dir, engine=migration_engine)

        async with migration_engine.connect() as conn:
            applied = {row[0] for row in (await conn.execute(
                text("SELECT version FROM schema_migrations")
            )).fetchall()}
        assert "901" not in applied

        # L'opérateur corrige la migration → nouveau démarrage
        path.write_text("CREATE TABLE IF NOT EXISTS zz_fixed (id INTEGER PRIMARY KEY);\n")
        await database.apply_migrations(migrations_dir=migrations_dir, engine=migration_engine)

        async with migration_engine.connect() as conn:
            applied = {row[0] for row in (await conn.execute(
                text("SELECT version FROM schema_migrations")
            )).fetchall()}
        assert "901" in applied, "la migration corrigée n'a pas été rejouée"


class TestQuoteAwareSplit:
    async def test_semicolon_inside_string_not_split(self, migration_engine, migrations_dir):
        (migrations_dir / "902_test_quote.sql").write_text(
            "CREATE TABLE IF NOT EXISTS zz_notes (id INTEGER PRIMARY KEY, value TEXT);\n"
            "INSERT INTO zz_notes (value) VALUES ('a;b;c');\n"
        )
        await database.apply_migrations(migrations_dir=migrations_dir, engine=migration_engine)

        async with migration_engine.connect() as conn:
            values = [row[0] for row in (await conn.execute(
                text("SELECT value FROM zz_notes")
            )).fetchall()]
        assert values == ["a;b;c"], "le ';' dans la chaîne a cassé le statement"


class TestCommentApostrophes:
    """Bug 2.30.2 : une apostrophe dans un commentaire SQL ('d'ingestion') ouvre
    une chaîne fantôme dans _split_sql_statements (le split s'exécutait AVANT le
    strip des commentaires) : tous les ';' suivants sont avalés, la migration
    part en un seul statement fusionné → asyncpg 'cannot insert multiple
    commands' → jamais marquée appliquée (bloquant fresh-install, ex. exports
    003_create_exports / 006_create_export_requests).
    """

    def test_split_ignores_apostrophes_in_comments(self):
        sql = (
            "-- Tables d'ingestion des exports externes.\n"
            "CREATE TABLE zz_a (id INTEGER);\n"
            "-- demande d'export en 2 phases\n"
            "CREATE TABLE zz_b (id INTEGER);\n"
        )
        statements = database._split_sql_statements(database._strip_sql_comments(sql))
        assert len(statements) == 2, (
            f"attendu 2 statements, obtenu {len(statements)} : {statements!r}"
        )

    async def test_apostrophe_in_full_line_comment(self, migration_engine, migrations_dir):
        (migrations_dir / "904_test_comment.sql").write_text(
            "-- Tables d'ingestion des exports externes.\n"
            "CREATE TABLE IF NOT EXISTS zz_cmt_a (id INTEGER PRIMARY KEY);\n"
            "-- demande d'export en 2 phases\n"
            "CREATE TABLE IF NOT EXISTS zz_cmt_b (id INTEGER PRIMARY KEY);\n"
        )
        await database.apply_migrations(migrations_dir=migrations_dir, engine=migration_engine)

        async with migration_engine.connect() as conn:
            tables = {row[0] for row in (await conn.execute(
                text("SELECT name FROM sqlite_master WHERE type='table'")
            )).fetchall()}
        assert "zz_cmt_a" in tables and "zz_cmt_b" in tables, \
            "les apostrophes des commentaires ont fusionné les statements"

        async with migration_engine.connect() as conn:
            applied = {row[0] for row in (await conn.execute(
                text("SELECT version FROM schema_migrations")
            )).fetchall()}
        assert "904" in applied

    async def test_apostrophe_in_inline_comment(self, migration_engine, migrations_dir):
        (migrations_dir / "905_test_inline.sql").write_text(
            "CREATE TABLE IF NOT EXISTS zz_inl_a (id INTEGER);  -- usage d'export\n"
            "CREATE TABLE IF NOT EXISTS zz_inl_b (id INTEGER);\n"
        )
        await database.apply_migrations(migrations_dir=migrations_dir, engine=migration_engine)

        async with migration_engine.connect() as conn:
            tables = {row[0] for row in (await conn.execute(
                text("SELECT name FROM sqlite_master WHERE type='table'")
            )).fetchall()}
        assert "zz_inl_a" in tables and "zz_inl_b" in tables

    def test_strip_keeps_double_dash_inside_string(self):
        """Un '--' à l'intérieur d'une chaîne quotée n'est PAS un commentaire."""
        sql = "INSERT INTO zz_t (v) VALUES ('a--b');"
        stripped = database._strip_sql_comments(sql)
        assert "'a--b'" in stripped, "le '--' de la chaîne a été traité comme commentaire"


class TestHappyPath:
    async def test_successful_migration_marked_applied(self, migration_engine, migrations_dir):
        (migrations_dir / "903_test_ok.sql").write_text(
            "CREATE TABLE IF NOT EXISTS zz_happy (id INTEGER PRIMARY KEY);\n"
        )
        await database.apply_migrations(migrations_dir=migrations_dir, engine=migration_engine)

        async with migration_engine.connect() as conn:
            applied = {row[0] for row in (await conn.execute(
                text("SELECT version FROM schema_migrations")
            )).fetchall()}
            # Re-run : pas de doublon, pas d'erreur
        await database.apply_migrations(migrations_dir=migrations_dir, engine=migration_engine)
        assert "903" in applied


class TestDollarQuotedBlocks:
    """Bug 2.34.0 → 2.34.1 : _split_sql_statements ignorait les blocs
    dollar-quoted ($$...$$ / $tag$...$tag$) du plpgsql. Les ';' du CORPS du
    bloc (RETURN NEW;, END;) tronquaient le CREATE FUNCTION → asyncpg
    'unterminated dollar-quoted string' → migration jamais appliquée et
    re-jouée en échec à chaque boot (exemple-app 005_add_fulltext_search,
    première app avec une migration plpgsql app-side).
    """

    FULLTEXT_SHAPE = (
        "-- Migration: full-text search\n"
        "CREATE TABLE IF NOT EXISTS zz_ft (id INTEGER, title TEXT, body TEXT);\n"
        "CREATE OR REPLACE FUNCTION zz_ft_update() RETURNS trigger AS $$\n"
        "BEGIN\n"
        "    NEW.title := setweight(to_tsvector('french', coalesce(NEW.title, '')), 'A')\n"
        "        || setweight(to_tsvector('french', 'l''objet; suite'), 'B');\n"
        "    RETURN NEW;\n"
        "END;\n"
        "$$ LANGUAGE plpgsql;\n"
        "CREATE TRIGGER trg_zz_ft BEFORE INSERT ON zz_ft\n"
        "    FOR EACH ROW EXECUTE FUNCTION zz_ft_update();\n"
    )

    def test_split_respects_dollar_quoted_body(self):
        """Le corps du bloc $$ (avec ';' et chaînes françaises) reste UN statement."""
        statements = database._split_sql_statements(
            database._strip_sql_comments(self.FULLTEXT_SHAPE)
        )
        assert len(statements) == 3, (
            f"attendu 3 statements (table, function, trigger), obtenu {len(statements)} : "
            f"{statements!r}"
        )
        fn = statements[1]
        assert "$$" in fn and "RETURN NEW;" in fn and "LANGUAGE plpgsql" in fn, (
            "le corps plpgsql a été tronqué au premier ';' interne"
        )

    def test_dollar_tag_with_dollars_inside(self):
        """$tag$...$$...$tag$ : un $$ interne n'ouvre PAS un bloc."""
        sql = (
            "CREATE OR REPLACE FUNCTION zz_tag() RETURNS void AS $fn$\n"
            "    RAISE NOTICE 'delim $$ interne';\n"
            "$fn$ LANGUAGE plpgsql;\n"
            "CREATE TABLE zz_tag_t (id INTEGER);\n"
        )
        statements = database._split_sql_statements(
            database._strip_sql_comments(sql)
        )
        assert len(statements) == 2, (
            f"le $$ interne du tag $fn$ a ouvert un bloc fantôme : {statements!r}"
        )

    def test_dollars_inside_string_do_not_open_block(self):
        """Un '$$' dans une chaîne quotée n'ouvre pas un bloc dollar."""
        sql = (
            "CREATE TABLE zz_d (v TEXT);\n"
            "INSERT INTO zz_d (v) VALUES ('prix $$ et $$ fin');\n"
            "CREATE TABLE zz_d2 (id INTEGER);\n"
        )
        statements = database._split_sql_statements(
            database._strip_sql_comments(sql)
        )
        assert len(statements) == 3, f"{statements!r}"
        assert any("'prix $$ et $$ fin'" in s for s in statements)

    def test_inline_comment_with_dollars_is_stripped_before_split(self):
        """Un commentaire inline contenant '$$' est strippé AVANT le split :
        il ne doit pas ouvrir un bloc fantôme."""
        sql = (
            "CREATE TABLE zz_c (id INTEGER);  -- bloc $$ factice dans commentaire\n"
            "CREATE TABLE zz_c2 (id INTEGER);\n"
        )
        statements = database._split_sql_statements(
            database._strip_sql_comments(sql)
        )
        assert len(statements) == 2, f"{statements!r}"
