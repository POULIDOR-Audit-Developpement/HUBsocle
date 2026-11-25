# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)
import re

"""
Configuration de la base de données PostgreSQL avec SQLAlchemy async.
"""
from sqlalchemy.ext.asyncio import create_async_engine, AsyncSession, async_sessionmaker
from sqlalchemy.orm import DeclarativeBase
from sqlalchemy import text
from typing import AsyncGenerator
from pathlib import Path
import logging

from hub_socle.config import get_settings

logger = logging.getLogger(__name__)


class Base(DeclarativeBase):
    """Base class pour tous les modèles SQLAlchemy."""
    pass


# Engine async
engine = create_async_engine(
    get_settings().database_url,
    echo=get_settings().DEBUG,
    pool_pre_ping=True,
    pool_size=5,
    max_overflow=10,
    pool_timeout=30,
    pool_recycle=1800,  # Recycler les connexions toutes les 30 min
)

# Session factory
async_session_maker = async_sessionmaker(
    engine,
    class_=AsyncSession,
    expire_on_commit=False,
)


# Alias de l'engine global (permet à apply_migrations(engine=...) d'avoir un
# paramètre nommé naturellement sans masquer la globale).
_default_engine = engine


async def get_db() -> AsyncGenerator[AsyncSession, None]:
    """
    Dépendance FastAPI pour obtenir une session de base de données.

    Sémantique commit :
    - FastAPI (≥ 0.106) exécute le teardown de cette dépendance APRÈS l'envoi
      de la réponse : le teardown commite après l'envoi de la réponse — les
      handlers d'écriture (POST/PUT/DELETE qui mutent via db) doivent donc
      commiter explicitement AVANT de répondre (`await db.commit()` en
      dernière instruction, point de commit unique qui préserve l'atomicité
      des handlers multi-écritures) pour que les clients automatisés
      enchaînant écriture → lecture voient leurs écritures dès le retour du
      handler (observé en prod : POST 201 → PUT immédiat → 404, ligne pas
      encore commitée).
    - Le commit du teardown est conservé en filet de sécurité : un second
      commit sans changement en attente est un no-op.

    Usage:
        @app.get("/items")
        async def get_items(db: AsyncSession = Depends(get_db)):
            ...
    """
    async with async_session_maker() as session:
        try:
            yield session
            await session.commit()
        except Exception:
            await session.rollback()
            raise


async def init_db():
    """Initialise la base de données (crée les tables si elles n'existent pas)."""
    try:
        async with engine.begin() as conn:
            # checkfirst=True évite les erreurs si les tables existent déjà
            await conn.run_sync(Base.metadata.create_all, checkfirst=True)
    except Exception as e:
        # Ignorer les erreurs de tables/types existants (race condition avec HTTPS/HTTP)
        error_msg = str(e).lower()
        if "already exists" in error_msg or "duplicate key" in error_msg:
            pass  # Table ou type déjà créé par l'autre instance
        else:
            raise


async def close_db():
    """Ferme les connexions à la base de données."""
    await engine.dispose()


def _strip_sql_comments(sql_block: str) -> str:
    """Retire les commentaires SQL (--) d'un bloc : lignes entières ET fins de
    ligne, en ignorant les occurrences de '--' placées dans une chaîne quotée
    ('...' avec échappement '' en SQL).

    Doit être appelé AVANT _split_sql_statements : une apostrophe dans un
    commentaire (« d'ingestion ») ouvre sinon une chaîne fantôme dans le
    splitter, qui avale tous les ';' suivants et fusionne la migration entière
    en un statement → échec systématique, migration jamais appliquée
    (bug 2.30.2 : fresh-install bloquée, ex. une app fine, migrations 003/006).
    """
    cleaned_lines: list[str] = []
    for line in sql_block.splitlines():
        out: list[str] = []
        in_string = False
        i = 0
        while i < len(line):
            ch = line[i]
            if in_string:
                out.append(ch)
                if ch == "'":
                    if i + 1 < len(line) and line[i + 1] == "'":
                        out.append("'")  # '' échappé → un seul quote
                        i += 1
                    else:
                        in_string = False
            elif ch == "'":
                in_string = True
                out.append(ch)
            elif ch == '-' and line[i + 1:i + 2] == '-':
                break  # commentaire → on coupe jusqu'à la fin de ligne
            else:
                out.append(ch)
            i += 1
        cleaned_lines.append(''.join(out).rstrip())
    return '\n'.join(cleaned_lines).strip()


def _split_sql_statements(sql: str) -> list[str]:
    """Split un script SQL sur ';' en ignorant les points-virgules placés
    dans des chaînes quotées ('...' avec échappement '' en SQL) ET dans les
    blocs dollar-quoted ($$...$$ / $tag$...$tag$) du plpgsql.

    Un split naïf sur ';' casse les statements contenant une valeur du type
    VALUES ('a;b') — le statement tronqué échoue et la donnée est perdue.
    Sans prise en compte des blocs dollar, un CREATE FUNCTION plpgsql est
    tronqué au premier ';' de son corps (RETURN NEW;) → asyncpg
    'unterminated dollar-quoted string' → migration jamais appliquée,
    re-jouée en échec à chaque boot (exemple-app 005, socle 2.34.1).
    """
    dollar_tag_re = re.compile(r"\$[A-Za-z_][A-Za-z0-9_]*\$|\$\$")
    statements: list[str] = []
    buf: list[str] = []
    in_string = False
    dollar_tag: str | None = None
    i = 0
    n = len(sql)
    while i < n:
        ch = sql[i]
        if dollar_tag is not None:
            # Corps de bloc dollar-quoted : tout est littéral sauf la fermeture.
            if sql.startswith(dollar_tag, i):
                buf.append(dollar_tag)
                i += len(dollar_tag)
                dollar_tag = None
            else:
                buf.append(ch)
                i += 1
            continue
        if in_string:
            buf.append(ch)
            if ch == "'":
                if i + 1 < n and sql[i + 1] == "'":
                    buf.append("'")  # '' échappé → un seul quote
                    i += 1
                else:
                    in_string = False
            i += 1
            continue
        if ch == "'":
            in_string = True
            buf.append(ch)
            i += 1
            continue
        if ch == "$":
            # Un '$$' DANS une chaîne n'arrive jamais ici (in_string ci-dessus).
            m = dollar_tag_re.match(sql, i)
            if m:
                dollar_tag = m.group(0)
                buf.append(dollar_tag)
                i = m.end()
            else:
                buf.append(ch)
                i += 1
            continue
        if ch == ";":
            statements.append("".join(buf))
            buf = []
            i += 1
            continue
        buf.append(ch)
        i += 1
    if buf:
        statements.append("".join(buf))
    return statements


def _migrations_dirs() -> list[Path]:
    """Dossiers de migrations : socle (package) puis app (/app/migrations)."""
    dirs = [Path(__file__).parent / "migrations", Path("/app/migrations")]
    return [d for d in dirs if d.is_dir()]


async def apply_migrations(
    migrations_dir: Path = None,
    engine=None,
):
    """
    Applique automatiquement les migrations SQL depuis les dossiers de
    migrations (socle 090+ puis app 001-08x, fusion triée par nom de fichier).
    Utilise une table schema_migrations pour suivre les migrations appliquées.
    Les fichiers doivent suivre le format NNN_description.sql (ex: 001_add_column.sql).

    Chaque statement est isolé via SAVEPOINT pour éviter qu'un échec
    (ex: colonne déjà existante) n'avorte toute la transaction PostgreSQL.

    Fiabilité : une migration n'est marquée « appliquée » que si TOUS ses
    statements passent. En cas d'échec partiel, elle n'est PAS enregistrée
    (log ERROR) et sera re-jouée au prochain démarrage — les migrations
    doivent donc être idempotentes (IF NOT EXISTS, ALTER tolérant, etc.).

    Args:
        migrations_dir: dossier unique de migrations (défaut : multi-dossiers
            socle + app via _migrations_dirs()) — injectable pour les tests.
        engine: engine SQLAlchemy async cible (défaut : engine global).
    """
    if migrations_dir is None:
        dirs = _migrations_dirs()
    else:
        dirs = [Path(migrations_dir)]
    dirs = [d for d in dirs if d.is_dir()]
    if not dirs:
        logger.info("ℹ️ Pas de dossier migrations — aucune migration à appliquer")
        return

    # Lister et trier les fichiers de migration (socle 090+ et app 001-0xx coexistent)
    migration_files = sorted({f for d in dirs for f in d.glob("*.sql")}, key=lambda p: p.name)
    if not migration_files:
        return

    target_engine = engine or _default_engine

    async with target_engine.begin() as conn:
        # Créer la table de suivi si elle n'existe pas
        # (CURRENT_TIMESTAMP : accepté par PostgreSQL ET SQLite)
        await conn.execute(text("""
            CREATE TABLE IF NOT EXISTS schema_migrations (
                version VARCHAR(10) PRIMARY KEY,
                filename VARCHAR(255) NOT NULL,
                applied_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP
            )
        """))

        # Récupérer les migrations déjà appliquées
        result = await conn.execute(text("SELECT version FROM schema_migrations"))
        applied = {row[0] for row in result.fetchall()}

        # Appliquer les nouvelles migrations dans l'ordre
        for mf in migration_files:
            version = mf.name.split('_')[0]
            if version in applied:
                continue

            logger.info(f"📦 Application de la migration {mf.name}...")
            sql = mf.read_text()
            failed_statements = 0
            # Strip des commentaires AVANT le split : une apostrophe dans un
            # commentaire (« d'ingestion ») ouvre sinon une chaîne fantôme dans
            # le splitter → tous les ';' avalés → un seul statement fusionné →
            # migration jamais appliquée (bug 2.30.2, ex. une app fine, migrations 003/006).
            for statement in _split_sql_statements(_strip_sql_comments(sql)):
                statement = statement.strip()
                if statement:
                    try:
                        await conn.execute(text("SAVEPOINT migration_stmt"))
                        await conn.execute(text(statement))
                        await conn.execute(text("RELEASE SAVEPOINT migration_stmt"))
                    except Exception as e:
                        await conn.execute(text("ROLLBACK TO SAVEPOINT migration_stmt"))
                        failed_statements += 1
                        logger.warning(f"Migration {mf.name} statement en échec: {e}")

            if failed_statements:
                # NE PAS marquer appliquée : elle sera re-jouée au prochain
                # démarrage (les statements déjà passés doivent être idempotents).
                logger.error(
                    f"❌ Migration {mf.name} partiellement appliquée "
                    f"({failed_statements} statement(s) en échec) — NON marquée "
                    f"appliquée, nouvelle tentative au prochain démarrage"
                )
                continue

            await conn.execute(text(
                "INSERT INTO schema_migrations (version, filename) VALUES (:v, :f)"
            ), {"v": version, "f": mf.name})
            logger.info(f"✅ Migration {mf.name} appliquée")
