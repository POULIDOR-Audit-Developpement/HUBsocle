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
    """Retire les lignes de commentaires SQL (--) d'un bloc et renvoie le SQL nettoyé."""
    lines = [line for line in sql_block.splitlines() if not line.strip().startswith('--')]
    return '\n'.join(lines).strip()


def _migrations_dirs() -> list[Path]:
    """Dossiers de migrations : socle (package) puis app (/app/migrations)."""
    dirs = [Path(__file__).parent / "migrations", Path("/app/migrations")]
    return [d for d in dirs if d.is_dir()]


async def apply_migrations():
    """
    Applique automatiquement les migrations SQL depuis le dossier migrations/.
    Utilise une table schema_migrations pour suivre les migrations appliquées.
    Les fichiers doivent suivre le format NNN_description.sql (ex: 001_add_column.sql).
    
    Chaque statement est isolé via SAVEPOINT pour éviter qu'un échec
    (ex: colonne déjà existante) n'avorte toute la transaction PostgreSQL.
    """
    dirs = _migrations_dirs()
    if not dirs:
        logger.info("ℹ️ Pas de dossier migrations — aucune migration à appliquer")
        return

    # Lister et trier les fichiers de migration (socle 090+ et app 001-0xx coexistent)
    migration_files = sorted({f for d in dirs for f in d.glob("*.sql")}, key=lambda p: p.name)
    if not migration_files:
        return

    async with engine.begin() as conn:
        # Créer la table de suivi si elle n'existe pas
        await conn.execute(text("""
            CREATE TABLE IF NOT EXISTS schema_migrations (
                version VARCHAR(10) PRIMARY KEY,
                filename VARCHAR(255) NOT NULL,
                applied_at TIMESTAMP DEFAULT NOW()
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
            for statement in sql.split(';'):
                statement = _strip_sql_comments(statement)
                if statement:
                    try:
                        await conn.execute(text("SAVEPOINT migration_stmt"))
                        await conn.execute(text(statement))
                        await conn.execute(text("RELEASE SAVEPOINT migration_stmt"))
                    except Exception as e:
                        await conn.execute(text("ROLLBACK TO SAVEPOINT migration_stmt"))
                        logger.warning(f"Migration {mf.name} statement ignoré: {e}")

            await conn.execute(text(
                "INSERT INTO schema_migrations (version, filename) VALUES (:v, :f)"
            ), {"v": version, "f": mf.name})
            logger.info(f"✅ Migration {mf.name} appliquée")
