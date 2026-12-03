#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""
INITIALISE v2 — Générateur d'apps fines sur socle POULIDOR.

Génère une application fine clé en main, conforme au pattern validé en
production (pilote `exemple-app`, durci par le canari `canary-socle`,
socle 2.22.5) — cf. docs/REFERENCE-APP-FINE.md :

  - backend mince : register_settings_extra AVANT imports de routes,
    commits explicites en fin de handler d'écriture, CRUD /api/items
    cloisonné par owner, migration 001_create_items.sql, tests hermétiques
    dont le test 2-sessions (visibilité commit explicite) ;
  - frontend mince : @poulidor/hub-socle (file:../socle/frontend),
    preserveSymlinks: true, arbre ErrorBoundary>ConfigProvider>AuthProvider>
    QueryClientProvider, design HUBCSS /design-system/current ;
  - docker durci : FROM poulidor/socle-api:${APP_SOCLE_VERSION:?},
    additional_contexts socle (chemin CALCULÉ, jamais deviné),
    volumes slug-based, subnet épinglé, ssl/.gitkeep, contexte de build =
    racine de l'app (les deux backends — parité template) ;
  - infra copiée depuis HUBapp_TEMPLATE_base (Makefile, scripts, ACTIONS,
    hub_mcp, docs, .opencode, nginx, docker-compose.https.yml — chargé par
    la cible `up` du Makefile dès que HTTPS_ENABLED != false — et
    frontend/scripts — `make lint-classes`, classes HUBCSS « fantômes »)
    — JAMAIS les wrappers INITIALISE.* ni init_new_app.* (relancer le
    INITIALISE du template sur une app v2 la re-transforme en pattern gras) ;
    fichiers optionnels ignorés avec warning, template JAMAIS modifié ;
  - manifestes Hub à la racine (les deux backends) : hub-app.yaml (schéma
    hub.poulidor/v1 — catalogue « Apps GitHub » / ajout par l'UI Hub ;
    metadata.repository renseigné si --github ORG) + depends.yaml
    (dépendances inter-apps, embarqué dans l'image : COPY /app/depends.yaml) ;
  - git init -b main + commit 0.1.0 ;
  - ZÉRO réseau au scaffold (aucun pip/npm/docker pull ; docker est
    uniquement interrogé localement si --subnet est absent).

Usage :
  python3 INITIALISE.py --name "Mon App" --slug mon-app [--description "Desc"] \
      [--backend {python,rust}] [--target DIR] [--template-root DIR] \
      [--api-port P] [--frontend-port P] [--subnet 10.50.N.0/24] [--no-symlink] \
      [--github ORG]

Point d'entrée recommandé (méta-repo POULIDOR) :
  bash scripts/create_app.sh <slug> [--backend rust] [--name "Nom affiché"]

--description est optionnel (défaut : le nom).
--backend rust génère un backend Rust (crate __slug__ + hub-client embarqué,
miroir HUBsocle/rust/app-skeleton — Dockerfile dataplane, Makefile patché
sync-env/test) ; python (défaut) = socle FastAPI. Mêmes manifestes Hub,
même infra et même compose durci (contexte de build = racine) pour les deux.
"""
import argparse
import datetime as _dt
import json
import os
import re
import shutil
import socket
import subprocess
import sys
from pathlib import Path

SOCLE_ROOT = Path(__file__).resolve().parent

# ------------------------------------------------------------------
# Infra copiée depuis le template (READ-ONLY) — entrées optionnelles :
# absent => warning + skip. Le template n'est JAMAIS modifié.
# NB : backend/ et frontend/ du template (ancien pattern "gras") ne sont
# PAS copiés — seuls pytest.ini, docker-entrypoint.sh, public/design-system
# (HUBCSS) et frontend/scripts (outils lint-classes.mjs / verify-ui.mjs,
# zéro code métier) le sont ; le code métier est embarqué ci-dessous, dérivé
# du canari.
# docker-compose.https.yml : override chargé par la cible `up` du Makefile
# copié (`-f docker-compose.yml -f docker-compose.https.yml`) dès que
# HTTPS_ENABLED != false — absent, `make up` casse à la première activation
# HTTPS. frontend/scripts : `make lint-classes` = `cd frontend && npm run
# lint:classes` → scripts/lint-classes.mjs (script npm de
# FRONTEND_PACKAGE_JSON, chemin relatif à frontend/) ; verify-ui.mjs
# (Playwright, config à fournir par l'app) voyage avec, sans effet de bord.
# JAMAIS les wrappers INITIALISE.* (racine, ACTIONS/*) ni init_new_app.* :
# relancer le INITIALISE du template sur une app v2 la re-transforme en
# pattern gras. Ni les tests test_init_* du template, qui importent ce
# module : orphelins dans une app v2, ils cassent la collecte de tout pytest
# lancé à la racine de l'app (ModuleNotFoundError: INITIALISE).
# Chaque entrée listée DOIT exister dans le vrai template
# (une entrée fantôme = un warning à chaque génération).
# ------------------------------------------------------------------
INFRA_FILES = [
    "Makefile",
    "nginx.conf",
    "nginx-ssl.conf",
    "security-headers.conf",
    "docker-compose.https.yml",
    ".dockerignore",
    ".gitignore",
    "opencode.json",
    "frontend/docker-entrypoint.sh",
]
# Copiés en python seulement (pas de reste Python dans un backend Rust).
INFRA_FILES_PYTHON_ONLY = [
    "backend/pytest.ini",
]
INFRA_DIRS = [
    "scripts",
    "ACTIONS",
    "hub_mcp",
    "docs",
    ".github/instructions",
    ".opencode",
    "frontend/public/design-system",
    "frontend/scripts",
]
COPY_EXCLUDE = shutil.ignore_patterns(
    ".git", ".worktrees", "__pycache__", ".pytest_cache",
    "node_modules", "dist", ".superpowers",
    "INITIALISE.*", "init_new_app.*", "test_init_*",
)
EXEC_FILES = [
    "frontend/docker-entrypoint.sh",
    "scripts/generate-ssl.sh", "scripts/install-hooks.sh",
    "scripts/git-hooks/pre-commit",
]

# Plages de détection = POOL D'ALLOCATION DU HUB (HUB_base/hub/app/config.py :
# app_port_api_start/end, app_port_frontend_start/end ; frontend par pas de 2 =
# port + HTTPS). Hors pool ⇒ `make sync-env` répond 409 « conflit d'allocation »
# et n'écrit pas le .env — l'app ne démarre pas (template ≥ 2.40.4 réconcilie les
# ports du .env auprès du Hub ; labo 03/12/2026).
API_PORT_RANGE = (9000, 9499)
FRONT_PORT_RANGE = (4200, 4699)
SUBNET_SWEEP = range(1, 100)          # 10.50.1.0/24 .. 10.50.99.0/24
SUBNET_FALLBACK = "10.50.40.0/24"
SLUG_RE = re.compile(r"^[a-z0-9][a-z0-9-]*$")
ITEMS_MAX_NAME_LENGTH_DEFAULT = 120


# ==================================================================
# TEMPLATES EMBARQUÉS — dérivés du canari (sources : app pilote
# + docs/REFERENCE-APP-FINE.md). Substitutions par jetons __X__ via
# render() (jamais f-strings : les templates contiennent des braces
# JS/CSS/Python) — tokens disponibles : __NAME__ __slug__ __DESCRIPTION__
# __API_PORT__ __FRONTEND_PORT__ __FRONTEND_HTTPS_PORT__ __SUBNET__
# __SOCLE_VERSION__ __SOCLE_RELPATH__ __ITEMS_MAX_NAME_LENGTH__ __DATE__
# + manifeste Hub : __MANIFEST_NAME__ __MANIFEST_DESCRIPTION__
# __REPOSITORY_LINE__ (scalaires déjà quotés, jamais de render brut).
# ==================================================================

BACKEND_MAIN = '''"""__NAME__ — app fine sur socle hub-socle."""
from hub_socle import create_app, register_settings_extra

# Enregistrer les champs Settings métier AVANT d'importer les routes
# (elles capturent settings = get_settings() au niveau module — sinon la
# capture est "stale" et lève AttributeError au runtime, ticket C2 2.22.4).
register_settings_extra({
    "ITEMS_MAX_NAME_LENGTH": (int, __ITEMS_MAX_NAME_LENGTH__),
})

# Le socle monte un CRUD démo /api/items (hub_socle.routes.items, table
# "items" du registry) AVANT les routers métier — le premier enregistrement
# gagne le matching. L'app définit le sien : on vide le router démo AVANT
# create_app. Robuste toutes versions FastAPI (>= 0.141 représente les
# include_router par des _IncludedRouter paresseux : filtrer
# app.router.routes APRÈS create_app devient un no-op).
from hub_socle.routes.items import router as _demo_items_router  # noqa: E402

_demo_items_router.routes.clear()

from routes.items import router as items_router  # noqa: E402

app = create_app(routers=[items_router])
'''

BACKEND_MODELS = '''"""
Modèles SQLAlchemy — __NAME__.
"""
from datetime import datetime, timezone

from sqlalchemy import Column, DateTime, Index, String

# models_core.Base est le même declarative registry que hub_socle.database.Base
# (pattern canari, prescrit vs database.Base du pilote).
from hub_socle.models_core import Base

# Toutes les colonnes datetime utilisent TIMESTAMPTZ (timezone=True) pour
# rester cohérentes avec PostgreSQL (migrations) et datetime.now(timezone.utc).
_TZ_DT = DateTime(timezone=True)


class Item(Base):
    """Item métier minimal — CRUD cloisonné par owner.

    NB : table "app_items" (PAS "items") — le socle embarque déjà un modèle
    démo Item/table "items" dans son registry (hub_socle.models_core)."""
    __tablename__ = "app_items"
    __table_args__ = (
        Index("idx_app_items_owner", "owner"),
    )

    id = Column(String(36), primary_key=True, index=True)
    name = Column(String(255), nullable=False)
    owner = Column(String(100), nullable=False, index=True)
    created_at = Column(_TZ_DT, default=lambda: datetime.now(timezone.utc))

    def __repr__(self):
        return f"<Item(id='{self.id}', name='{self.name}', owner='{self.owner}')>"
'''

BACKEND_SCHEMAS = '''"""
Schémas Pydantic — __NAME__.
"""
from datetime import datetime

from pydantic import BaseModel, Field


class ItemCreate(BaseModel):
    """Création d'un item."""
    name: str = Field(..., min_length=1, description="Nom de l'item")


class ItemResponse(BaseModel):
    """Réponse avec un item."""
    id: str
    name: str
    owner: str
    created_at: datetime

    class Config:
        from_attributes = True


class MessageResponse(BaseModel):
    """Réponse simple avec message."""
    message: str
'''

BACKEND_ROUTES_INIT = '"""Routes métier de l\'app."""\n'

BACKEND_ROUTES_ITEMS = '''"""
Routes CRUD /api/items — __NAME__.

Pattern socle 2.22.5 (cf. docs/REFERENCE-APP-FINE.md) :
- require_role("user") sur chaque handler ;
- filtrage owner systématique (_get_owned_item couvre détail ET delete —
  pas de fuite inter-users par id) ;
- await db.commit() en DERNIÈRE instruction de chaque handler d'écriture :
  le teardown de get_db (FastAPI >= 0.106) s'exécute APRÈS l'envoi de la
  réponse — son commit est trop tard pour un client qui enchaîne
  écriture -> lecture (le teardown reste en filet).
"""
import uuid

from fastapi import APIRouter, Depends, HTTPException, status
from sqlalchemy import select
from sqlalchemy.ext.asyncio import AsyncSession

from hub_socle.auth import TokenPayload, require_role
from hub_socle.config import get_settings
from hub_socle.database import get_db
from models import Item
from schemas import ItemCreate, ItemResponse, MessageResponse

settings = get_settings()

router = APIRouter(prefix="/api/items", tags=["Items"])


async def _get_owned_item(db: AsyncSession, item_id: str, user: TokenPayload) -> Item:
    """Item du demandeur uniquement — 404 propre si absent, 403 si autrui."""
    item = await db.get(Item, item_id)
    if not item:
        raise HTTPException(
            status_code=status.HTTP_404_NOT_FOUND,
            detail="Item introuvable",
        )
    if item.owner != user.sub:
        raise HTTPException(
            status_code=status.HTTP_403_FORBIDDEN,
            detail="Action réservée au propriétaire",
        )
    return item


@router.post("", response_model=ItemResponse, status_code=status.HTTP_201_CREATED)
async def create_item(
    payload: ItemCreate,
    user: TokenPayload = Depends(require_role("user")),
    db: AsyncSession = Depends(get_db),
):
    """Crée un item (201). Garde métier ITEMS_MAX_NAME_LENGTH -> 422."""
    if len(payload.name) > settings.ITEMS_MAX_NAME_LENGTH:
        raise HTTPException(
            status_code=status.HTTP_422_UNPROCESSABLE_ENTITY,
            detail=(
                f"Nom trop long : {len(payload.name)} caractères "
                f"(maximum {settings.ITEMS_MAX_NAME_LENGTH})"
            ),
        )
    item = Item(id=str(uuid.uuid4()), name=payload.name, owner=user.sub)
    db.add(item)
    await db.flush()
    await db.refresh(item)
    # Commit explicite : dernière instruction du handler d'écriture
    await db.commit()
    return ItemResponse.model_validate(item)


@router.get("", response_model=list[ItemResponse])
async def list_items(
    user: TokenPayload = Depends(require_role("user")),
    db: AsyncSession = Depends(get_db),
):
    """Liste les items de l'utilisateur courant (cloisonnement owner)."""
    result = await db.execute(
        select(Item).where(Item.owner == user.sub).order_by(Item.created_at.desc())
    )
    return [ItemResponse.model_validate(row) for row in result.scalars().all()]


@router.get("/{item_id}", response_model=ItemResponse)
async def get_item(
    item_id: str,
    user: TokenPayload = Depends(require_role("user")),
    db: AsyncSession = Depends(get_db),
):
    """Récupère un item du demandeur."""
    item = await _get_owned_item(db, item_id, user)
    return ItemResponse.model_validate(item)


@router.delete("/{item_id}", response_model=MessageResponse)
async def delete_item(
    item_id: str,
    user: TokenPayload = Depends(require_role("user")),
    db: AsyncSession = Depends(get_db),
):
    """Supprime un item du demandeur (200)."""
    item = await _get_owned_item(db, item_id, user)
    await db.delete(item)
    # Commit explicite : dernière instruction du handler d'écriture
    await db.commit()
    return MessageResponse(message="Item supprimé")
'''

BACKEND_MIGRATION = '''-- __NAME__ : table app_items (CRUD métier minimal)
-- Appliquée automatiquement au boot par hub_socle.database.apply_migrations
-- (table schema_migrations, format NNN_description.sql).
-- NB : "app_items" (PAS "items") — la table "items" appartient au modèle
-- démo du socle (hub_socle.models_core.Item).
CREATE TABLE IF NOT EXISTS app_items (
    id VARCHAR(36) PRIMARY KEY,
    name VARCHAR(255) NOT NULL,
    owner VARCHAR(100) NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_app_items_owner ON app_items (owner);
'''

BACKEND_TESTS_INIT = '"""Tests backend de l\'app."""\n'

BACKEND_CONFTEST = '''"""
Configuration pytest — __NAME__.

Herméticité (pattern canari / HUBsocle backend) : l'env est positionné AVANT
tout import (settings évalués au 1er import), par ÉCRASEMENT — jamais
setdefault, sinon un env atelier (ex. APP_SLUG=...-ws) fuirait dans les tests.
"""
import asyncio
import os
import sys
import tempfile
from typing import AsyncGenerator, Generator
from unittest.mock import AsyncMock, MagicMock, patch

_test_uploads_dir = tempfile.mkdtemp(prefix="__slug___uploads_")
os.environ["UPLOADS_DIR"] = _test_uploads_dir
os.environ["APP_SLUG"] = "__slug__"
os.environ["ENABLE_DEMO_ENDPOINTS"] = "false"
# Offline déterministe : aucun appel réseau réel (Hub/DB) — échec instantané.
# NB : le lifespan socle est conçu pour tourner en mode dégradé sans Hub ni DB.
os.environ["HUB_HOST"] = "127.0.0.1"
os.environ["HUB_INTERNAL_HOST"] = "127.0.0.1"
os.environ["HUB_API_PORT"] = "1"
os.environ["POSTGRES_HOST"] = "127.0.0.1"
os.environ["POSTGRES_PORT"] = "1"

sys.path.insert(0, ".")

import pytest
from httpx import ASGITransport, AsyncClient
from sqlalchemy.ext.asyncio import AsyncSession, async_sessionmaker, create_async_engine

import models  # noqa: F401  # enregistre les modèles métier sur Base

from hub_socle.database import Base, get_db
from hub_socle.config import get_settings


@pytest.fixture(scope="session")
def event_loop() -> Generator:
    """Crée un event loop pour les tests async."""
    loop = asyncio.get_event_loop_policy().new_event_loop()
    yield loop
    loop.close()


def create_mock_token(
    username: str = "testuser",
    app_role: str = "user",
    token_type: str = "user",
):
    """Helper pour créer un TokenPayload mock."""
    from hub_socle.auth import TokenPayload

    return TokenPayload(
        sub=username,
        apps={get_settings().APP_SLUG: app_role} if app_role else {},
        token_type=token_type,
        exp=9999999999,
        iat=1000000000,
        jti="test-token-id",
    )


@pytest.fixture
def mock_hub_auth():
    """Mock de l'authentification Hub."""
    with patch("hub_socle.auth.hub_auth") as mock:
        mock.initialize = AsyncMock()
        mock.decode_token = MagicMock()
        yield mock


@pytest.fixture
async def db(tmp_path) -> AsyncGenerator[async_sessionmaker, None]:
    """Sessionmaker sur SQLite FICHIER — sessions indépendantes à vraies
    transactions isolées. (SQLite :memory: est inutilisable pour le test
    2-sessions : StaticPool partagerait une seule connexion et masquerait
    les écritures non commitées.)"""
    engine = create_async_engine(f"sqlite+aiosqlite:///{tmp_path}/test.db")
    async with engine.begin() as conn:
        await conn.run_sync(Base.metadata.create_all)
    maker = async_sessionmaker(engine, class_=AsyncSession, expire_on_commit=False)
    yield maker
    await engine.dispose()


@pytest.fixture
async def app_with_db(db, mock_hub_auth):
    """App réelle (VRAI lifespan) avec la dépendance get_db -> SQLite fichier."""
    from main import app

    async def override_get_db():
        async with db() as session:
            yield session

    app.dependency_overrides[get_db] = override_get_db
    yield app
    app.dependency_overrides.clear()


@pytest.fixture
async def client(app_with_db) -> AsyncGenerator[AsyncClient, None]:
    """Client HTTP + VRAI lifespan ASGI (app.router.lifespan_context —
    pattern HUBsocle backend/tests/test_create_app.py)."""
    async with app_with_db.router.lifespan_context(app_with_db):
        async with AsyncClient(
            transport=ASGITransport(app=app_with_db), base_url="http://test"
        ) as ac:
            yield ac


@pytest.fixture
async def authenticated_client(app_with_db, mock_hub_auth) -> AsyncGenerator[AsyncClient, None]:
    """Client authentifié avec un utilisateur standard (alice, rôle user)."""
    mock_hub_auth.decode_token.return_value = create_mock_token(
        username="alice", app_role="user"
    )
    async with app_with_db.router.lifespan_context(app_with_db):
        async with AsyncClient(
            transport=ASGITransport(app=app_with_db),
            base_url="http://test",
            headers={"Authorization": "Bearer mock_token"},
        ) as ac:
            yield ac
'''

BACKEND_TEST_ITEMS = '''"""
Tests CRUD /api/items — __NAME__ (miroir du jeu canari, 7 tests).

Le test 2-sessions est la preuve du commit explicite : handler appelé
directement avec une session A (SQLite fichier), lecture IMMÉDIATE par une
session B indépendante — l'écriture doit être visible sans attendre aucun
teardown de get_db (miroir test_commit_visibility.py du pilote /
test_get_db_write_visibility.py du socle 2.22.5).
"""
import pytest
from httpx import ASGITransport, AsyncClient
from sqlalchemy import select

import models
import main  # noqa: F401  # enregistre les champs Settings métier (ITEMS_MAX_NAME_LENGTH)
from hub_socle.auth import TokenPayload
from hub_socle.config import get_settings
from routes.items import create_item
from schemas import ItemCreate


def _token(username: str, app_role: str = "user") -> TokenPayload:
    """TokenPayload stub — identique au helper conftest.create_mock_token."""
    return TokenPayload(
        sub=username,
        apps={get_settings().APP_SLUG: app_role},
        token_type="user",
        exp=9999999999,
        iat=1000000000,
        jti=f"test-token-{username}",
    )


async def test_health_exposes_socle_version(client):
    r = await client.get("/api/health")
    assert r.status_code == 200
    body = r.json()
    assert body["status"] == "healthy"
    assert body["app"] == "__slug__"
    assert body["socle_version"] == "__SOCLE_VERSION__"


async def test_create_item_visible_by_independent_session(db):
    """Pattern 2-sessions get_db : l'item créé par le POST doit être VISIBLE
    par une autre session dès le retour du handler (preuve du commit
    explicite — sinon un client qui enchaîne écriture -> lecture reçoit 404)."""
    # 1. Handler appelé directement avec une session A (SQLite fichier)
    async with db() as db_a:
        resp = await create_item(
            payload=ItemCreate(name="visible"), user=_token("alice"), db=db_a
        )
        assert resp.id
        assert resp.owner == "alice"

    # 2. Lecture immédiate avec une session B INDÉPENDANTE
    async with db() as db_b:
        row = (
            await db_b.execute(
                select(models.Item).where(models.Item.owner == "alice")
            )
        ).scalar_one_or_none()
        assert row is not None, (
            "POST /api/items invisible par une autre session après le retour "
            "du handler (écriture restée non commitée dans la transaction A)"
        )
        assert row.name == "visible"


async def test_create_item_via_api_201(authenticated_client):
    r = await authenticated_client.post("/api/items", json={"name": "Premier item"})
    assert r.status_code == 201, r.text
    body = r.json()
    assert body["name"] == "Premier item"
    assert body["owner"] == "alice"
    assert body["created_at"]
    # visible dans la liste
    r = await authenticated_client.get("/api/items")
    assert r.status_code == 200
    assert any(i["name"] == "Premier item" for i in r.json())


async def test_list_items_filtered_by_owner(db, app_with_db, mock_hub_auth):
    """Cloisonnement owner : la liste de alice n'expose pas l'item de bob."""
    async with db() as session:
        await create_item(
            payload=ItemCreate(name="de-bob"), user=_token("bob"), db=session
        )

    mock_hub_auth.decode_token.return_value = _token("alice")
    async with app_with_db.router.lifespan_context(app_with_db):
        async with AsyncClient(
            transport=ASGITransport(app=app_with_db),
            base_url="http://t",
            headers={"Authorization": "Bearer t"},
        ) as c:
            r = await c.get("/api/items")
    assert r.status_code == 200
    names = [i["name"] for i in r.json()]
    assert "de-bob" not in names


async def test_create_item_name_too_long_422(authenticated_client):
    limit = get_settings().ITEMS_MAX_NAME_LENGTH
    r = await authenticated_client.post("/api/items", json={"name": "x" * (limit + 1)})
    assert r.status_code == 422
    assert str(limit) in r.text


async def test_get_unknown_item_404(authenticated_client):
    r = await authenticated_client.get("/api/items/id-inconnu")
    assert r.status_code == 404
    assert "introuvable" in r.json()["detail"].lower()


async def test_delete_item_then_404(authenticated_client):
    r = await authenticated_client.post("/api/items", json={"name": "a-supprimer"})
    item_id = r.json()["id"]
    r = await authenticated_client.delete(f"/api/items/{item_id}")
    assert r.status_code == 200
    assert "supprimé" in r.json()["message"].lower()
    r = await authenticated_client.get(f"/api/items/{item_id}")
    assert r.status_code == 404
'''

FRONTEND_PACKAGE_JSON = '''{
  "name": "__slug__-frontend",
  "version": "0.1.0",
  "private": true,
  "type": "module",
  "scripts": {
    "dev": "vite",
    "build": "vite build",
    "preview": "vite preview",
    "lint:classes": "node scripts/lint-classes.mjs"
  },
  "dependencies": {
    "@poulidor/hub-socle": "file:../socle/frontend",
    "@tanstack/react-query": "^5.62.0",
    "lucide-react": "^0.460.0",
    "react": "^18.2.0",
    "react-dom": "^18.2.0"
  },
  "devDependencies": {
    "@types/react": "^18.2.0",
    "@types/react-dom": "^18.2.0",
    "@vitejs/plugin-react": "^4.2.0",
    "vite": "^5.0.0"
  }
}
'''

FRONTEND_VITE_CONFIG = """import { defineConfig, loadEnv } from 'vite'
import react from '@vitejs/plugin-react'

export default defineConfig(({ mode }) => {
  const env = loadEnv(mode, process.cwd(), '')

  return {
    plugins: [react()],
    resolve: {
      // La dep @poulidor/hub-socle est un lien file: (symlink node_modules ->
      // HUBsocle) : préserver le chemin à travers le symlink pour que les
      // peer deps du socle (react, lucide-react, @tanstack/react-query) se
      // résolvent depuis les node_modules de l'app hôte.
      preserveSymlinks: true,
    },
    optimizeDeps: {
      esbuildOptions: {
        loader: { '.jsx': 'jsx' },
      },
    },
    server: {
      host: '0.0.0.0',
      port: 3000,
      proxy: {
        '/api': {
          target: 'http://localhost:__API_PORT__',
          changeOrigin: true,
        },
        '/hub': {
          target: `http://${env.HUB_HOST || 'localhost'}:${env.HUB_API_PORT || '8000'}`,
          changeOrigin: true,
          rewrite: (path) => path.replace(/^\\/hub/, ''),
        },
      },
    },
    build: {
      outDir: 'dist',
      sourcemap: false,
    },
  }
})
"""

FRONTEND_INDEX_HTML = '''<!DOCTYPE html>
<html lang="fr">
<head>
    <meta charset="UTF-8">
    <meta name="viewport" content="width=device-width, initial-scale=1.0">
    <title>__NAME__</title>
    <link rel="stylesheet" href="/design-system/current/global.css">
    <link rel="stylesheet" href="/design-system/current/fonts.css">
    <link rel="stylesheet" href="/design-system/current/bootstrap-icons/bootstrap-icons.css">
</head>
<body>
    <div id="root"></div>
    <script type="module" src="/src/main.jsx"></script>
</body>
</html>
'''

FRONTEND_MAIN_JSX = """import React from 'react'
import ReactDOM from 'react-dom/client'
import { QueryClientProvider } from '@tanstack/react-query'
import App from './App'
// Tout le socle est importé du paquet @poulidor/hub-socle (index.js exporte
// ErrorBoundary, ConfigProvider, AuthProvider, queryClient, LoginPrompt...).
import { ErrorBoundary } from '@poulidor/hub-socle'
import { ConfigProvider } from '@poulidor/hub-socle'
import { AuthProvider } from '@poulidor/hub-socle'
import { queryClient } from '@poulidor/hub-socle'
// Contrat CSS des composants socle (REFERENCE-APP-FINE.md §5.7) : les classes
// émises par les composants du paquet (header, message-*, login-prompt, btn…)
// ne sont PAS dans le build HUBCSS — sans cet import, Header / MessageBanner
// s'affichent sans style. Ordre : après les liens design-system de index.html,
// avant le CSS applicatif.
import '@poulidor/hub-socle/styles.css'
import './styles/index.css'

// Arbre providers : ErrorBoundary > ConfigProvider > AuthProvider > QueryClientProvider
ReactDOM.createRoot(document.getElementById('root')).render(
  <React.StrictMode>
    <ErrorBoundary>
      <ConfigProvider>
        <AuthProvider>
          <QueryClientProvider client={queryClient}>
            <App />
          </QueryClientProvider>
        </AuthProvider>
      </ConfigProvider>
    </ErrorBoundary>
  </React.StrictMode>
)
"""

FRONTEND_APP_JSX = """import { useEffect, useState } from 'react'
import { useAuth, useConfig, useApiQuery, useApiMutation } from '@poulidor/hub-socle'
import { LoginPrompt, MessageBanner, MessageArchive } from '@poulidor/hub-socle'
import Header from '@poulidor/hub-socle/components/Header.jsx'

function App() {
  const config = useConfig()
  const { isAuthenticated } = useAuth()
  const [name, setName] = useState('')

  // Shell — même contrat que HUBapp_TEMPLATE_base (routes/root.jsx) : thème
  // persisté, HUBCSS bascule les tokens --hub-* sur [data-theme="dark"] ;
  // le Header socle affiche version, statut Hub, dark mode et Déconnexion.
  const [theme, setTheme] = useState(() => localStorage.getItem('theme') || 'light')

  useEffect(() => {
    document.documentElement.setAttribute('data-theme', theme)
    localStorage.setItem('theme', theme)
  }, [theme])

  const toggleTheme = () => setTheme((prev) => (prev === 'dark' ? 'light' : 'dark'))

  // Lecture authentifiée : Bearer injecté automatiquement, no-op si non connecté
  // (auth: true → requête désactivée sans token), refresh auto sur 401.
  const itemsQuery = useApiQuery({ queryKey: ['items'], endpoint: '/api/items', auth: true })
  const items = itemsQuery.data || []

  // Mutations authentifiées (Bearer auto) + invalidation du cache ['items'].
  const addItem = useApiMutation({ endpoint: '/api/items', method: 'POST', invalidateKeys: [['items']] })
  const removeItem = useApiMutation({
    endpoint: ({ id }) => `/api/items/${id}`,
    method: 'DELETE',
    invalidateKeys: [['items']],
  })

  // Erreurs toujours affichables : detail (string OU tableau 422) / message / String
  // (évite le rendu « [object Object] » quand detail est un objet de validation).
  const formatError = (err) => {
    if (!err) return null
    return err.detail || err.message || String(err)
  }
  const error = formatError(itemsQuery.error) || formatError(addItem.error) || formatError(removeItem.error)

  if (!config.loaded) {
    return (
      <div className="loading">
        <p>Chargement de la configuration...</p>
      </div>
    )
  }

  const submitAdd = (e) => {
    e.preventDefault()
    addItem.mutate({ name }, { onSuccess: () => setName('') })
  }

  // Recette canonique HUBCSS (HOW2USE.md) : hub-shell > header global
  // (hors périmètre HUBCSS — le composant Header socle) > hub-container >
  // en-tête de page > un seul hub-toolbar (premier enfant du panneau) >
  // hub-panel hub-panel--padded. Zéro style en ligne : le build HUBCSS
  // remet les éléments à zéro (font-size inherit, fond transparent, sans
  // bordure) — nus, h1 / input / button / ul rendent une page déstylée.
  // Seules les classes du DS habillent la page (utilitaires livrés dans le
  // build : mt-*, space-y-*, gap-3, w-full, overflow-x-auto).
  return (
    <div className="hub-shell">
      <Header theme={theme} toggleTheme={toggleTheme} />
      <main className="hub-container">
        {!isAuthenticated ? (
          <LoginPrompt />
        ) : (
          <>
            {/* En-tête de page (PageHeader HUBCSS). Page racine : pas de
                retour (règle 1). Titre en span portant la classe du DS : le
                h1 de l'app est celui du Header socle — jamais de second h1. */}
            <div className="hub-page-header mt-5">
              <div className="hub-page-header-heading">
                <div className="hub-page-header-titlerow">
                  <span className="hub-page-header-title">__NAME__</span>
                </div>
                <div className="hub-page-header-meta">Items</div>
              </div>
            </div>
            {/* Règle 2 : le formulaire d'ajout EST l'unique toolbar, premier
                enfant du panneau (hub-toolbar = conteneur flex du DS). */}
            <section className="hub-panel hub-panel--padded space-y-4 mt-4">
              <form className="hub-toolbar" onSubmit={submitAdd}>
                <input
                  className="hub-input"
                  value={name}
                  onChange={(e) => setName(e.target.value)}
                  placeholder="Nouvel item"
                  aria-label="Nouvel item"
                />
                <button type="submit" className="hub-button" disabled={addItem.isPending}>
                  Ajouter
                </button>
              </form>
              {error && (
                <div className="hub-alert hub-alert-danger" role="alert">{error}</div>
              )}
              {itemsQuery.isLoading && (
                // Squelette du DS (SkeletonText) : conteneur + lignes, écart
                // par l'utilitaire gap-3 livré dans le build (0,75rem).
                <div className="hub-skeleton-text gap-3" role="status" aria-label="Chargement">
                  <div className="hub-skeleton" aria-hidden="true" />
                  <div className="hub-skeleton" aria-hidden="true" />
                  <div className="hub-skeleton" aria-hidden="true" />
                </div>
              )}
              {itemsQuery.isSuccess && items.length === 0 && (
                <div className="hub-empty-state">
                  <p className="hub-empty-state-title">Aucun item</p>
                  <p className="hub-empty-state-description">Ajoutez votre premier item ci-dessus.</p>
                </div>
              )}
              {items.length > 0 && (
                <div className="overflow-x-auto">
                  <table className="hub-table hub-table--bordered">
                    <thead>
                      <tr>
                        {/* w-full : la colonne action se réduit à son contenu. */}
                        <th scope="col" className="w-full">Nom</th>
                        <th scope="col" aria-label="Actions" />
                      </tr>
                    </thead>
                    <tbody>
                      {items.map((i) => (
                        <tr key={i.id}>
                          <td>{i.name}</td>
                          <td>
                            <button
                              type="button"
                              className="hub-button hub-button-secondary hub-button--sm"
                              onClick={() => removeItem.mutate({ id: i.id })}
                              aria-label={`Supprimer ${i.name}`}
                            >
                              Supprimer
                            </button>
                          </td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                </div>
              )}
            </section>
          </>
        )}
      </main>
      {/* Messagerie Hub (SSE) — flottants, null si non authentifié */}
      <MessageBanner />
      <MessageArchive />
    </div>
  )
}

export default App
"""

FRONTEND_INDEX_CSS = """/* __NAME__ — styles applicatifs.
   Le design system (HUBCSS) est servi depuis /design-system/current
   (cf. index.html) : ne pas dupliquer de tokens ici. Les classes
   composants du socle (header-version, theme-toggle, status-*, btn-*,
   message-*…) viennent de '@poulidor/hub-socle/styles.css' (main.jsx).

   Shell applicatif — recette canonique HUBCSS (HOW2USE.md) : hub-shell >
   header global > hub-container. Le header global est HORS périmètre
   HUBCSS : sa barre (surface, ombre, répartition, empilement mobile) se
   style ICI, en tokens --hub-* uniquement. */

.loading {
  display: flex;
  justify-content: center;
  align-items: center;
  height: 100dvh;
  font-size: 1.2rem;
  color: var(--hub-color-muted);
}

header {
  background: var(--hub-color-surface);
  padding: 15px 20px;
  box-shadow: var(--shadow-hub);
  display: flex;
  justify-content: space-between;
  align-items: center;
}

header h1 {
  font-size: var(--hub-font-size-2xl);
  color: var(--hub-color-accent);
}

/* Mobile : les groupes du header s'empilent au lieu de déborder
   horizontalement (le flex space-between compressait les libellés). */
@media (max-width: 768px) {
  header {
    flex-direction: column;
    align-items: flex-start;
    gap: 10px;
  }
}
"""

DOCKERFILE_BACKEND = '''# __NAME__ — app fine sur socle POULIDOR
# (cf. docs/REFERENCE-APP-FINE.md — le socle complet vient de l'image)
ARG SOCLE_VERSION
FROM poulidor/socle-api:${SOCLE_VERSION}
COPY backend/ /app/
COPY VERSION /app/VERSION
COPY depends.yaml /app/depends.yaml
'''

DOCKERFILE_BACKEND_RUST = '''# __NAME__ — backend Rust (crate __slug__, hub-client embarqué)
# Pattern dataplane (exemple-app) : build multi-stage — la couche des
# dépendances est mise en cache Docker tant que Cargo.toml / Cargo.lock ne
# changent pas ; runtime debian:bookworm-slim minimal + curl (healthcheck
# compose). Contexte de build = racine de l'app (cf. docker-compose.yml) :
# les sources COPY sont préfixées backend/, depends.yaml vit à la racine
# (parité template).
# NB : PAS d'image socle — le contrat Hub est la crate hub-client embarquée
# (parité avec le socle Python ; matrice : HUBsocle/rust/CHANGELOG.md).

# ─── Stage 1 : build cargo ───
FROM rust:1-slim-bookworm AS builder
WORKDIR /build

# Manifestes seuls d'abord : l'astuce du src fictif (dummy main/lib) force
# cargo à ne compiler QUE les dépendances — couche cache tant que les
# manifestes ne changent pas.
COPY backend/Cargo.toml backend/Cargo.lock ./
COPY backend/hub-client ./hub-client
RUN mkdir src \\
    && echo "fn main() {}" > src/main.rs \\
    && echo "" > src/lib.rs \\
    && cargo build --release \\
    && rm -rf src

# Vrai code : seul le crate __slug__ est recompilé (déps déjà en cache).
COPY backend/src ./src
COPY backend/migrations ./migrations
RUN touch src/main.rs src/lib.rs && cargo build --release

# ─── Stage 2 : runtime ───
FROM debian:bookworm-slim

# cwd = /app (fix C-1/I-1) : WORKDIR crée le dossier AVANT tout RUN/COPY —
# /app/VERSION écrit relatif, et le cache JWKS RELATIF du hub-client
# (auth.rs : « storage/hub_jwks_cache.json ») résout en /app/storage/
# (scriptible par appuser) au lieu de /storage (root, non scriptible).
WORKDIR /app

# curl : healthcheck compose (/api/health). ca-certificates : stock
# d'autorités pour le TLS sortant vers le Hub (register / M2M / JWKS).
# Sans frontend non interactif, chaque `apt-get install` du build émet des
# lignes « debconf: unable to initialize frontend » — l'export DEBIAN_FRONTEND
# du script d'installation n'entre pas dans docker build (convention
# HUB_base/hub/Dockerfile).
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update \\
    && apt-get install -y --no-install-recommends curl ca-certificates \\
    && rm -rf /var/lib/apt/lists/*

# Version exposée par /api/health (hub_client.config.app_version lit
# /app/VERSION). APP_VERSION vient de docker-compose (ARG) : la version
# exposée suit le .env de l'app. Contexte de build = racine de l'app.
ARG APP_VERSION=0.0.0
RUN echo "${APP_VERSION}" > VERSION

# Migrations : crate hub-client (090+ outbox) localisée au runtime via
# HUB_CLIENT_MIGRATIONS_DIR — CARGO_MANIFEST_DIR est un chemin de BUILD,
# absent du conteneur (pointeur G4). Migrations app (001-08x) en
# /app/migrations (dossier fusionné standard de run_lifespan).
COPY backend/hub-client/migrations /app/hub-client-migrations
ENV HUB_CLIENT_MIGRATIONS_DIR=/app/hub-client-migrations
COPY backend/migrations /app/migrations
# Dépendances inter-apps : lues au register (CWD /app) et poussées au Hub.
COPY depends.yaml /app/depends.yaml

COPY --from=builder /build/target/release/__slug__ /usr/local/bin/__slug__

# Dossiers d'exécution (credentials registry, uploads) — propriété de
# l'utilisateur applicatif (piège « PermissionError /app/storage »).
RUN useradd --system --no-create-home --shell /usr/sbin/nologin appuser \\
    && mkdir -p /app/storage /app/uploads \\
    && chown -R appuser /app/storage /app/uploads
USER appuser

# Port non privilégié → aucune cap nécessaire (le compose ajoute
# cap_drop ALL + no-new-privileges — durcissement inchangé).
EXPOSE 8000

ENTRYPOINT ["/usr/local/bin/__slug__"]
'''

DOCKERFILE_FRONTEND = '''# __NAME__ — frontend (build Vite + nginx non-root)
# Stage 1: Build React app
FROM node:20-alpine AS builder

# Version de l'application (passée au build)
ARG APP_VERSION=0.0.0

WORKDIR /app

# Copier le fichier VERSION pour injecter la vraie version au build Vite
COPY VERSION /tmp/VERSION

# Copier les fichiers de dépendances
COPY frontend/package.json frontend/package-lock.json* ./

# Socle frontend (contexte additionnel compose) : résout file:../socle/frontend
# DOIT être copié AVANT npm install (la dep file: est réifiée par npm).
COPY --from=socle /frontend /socle/frontend

# Installer les dépendances
RUN npm install

# Copier le code source
COPY frontend/ .

# Arguments de build (passés par docker-compose)
ARG VITE_API_PORT=__API_PORT__
ARG VITE_HUB_API_PORT=8000
ARG VITE_HUB_FRONTEND_PORT=80
ARG VITE_APP_SLUG=__slug__

# Variables d'environnement pour le build Vite
ENV VITE_API_PORT=$VITE_API_PORT
ENV VITE_HUB_API_PORT=$VITE_HUB_API_PORT
ENV VITE_HUB_FRONTEND_PORT=$VITE_HUB_FRONTEND_PORT
ENV VITE_APP_SLUG=$VITE_APP_SLUG

# Build de production
RUN RESOLVED_APP_VERSION="$(cat /tmp/VERSION 2>/dev/null || echo "$APP_VERSION")" \\
    && export VITE_APP_VERSION="$RESOLVED_APP_VERSION" \\
    && npm run build

# Stage 2: Serveur nginx
FROM nginx:alpine

# Installer openssl pour le support HTTPS
RUN apk add --no-cache openssl

# Version de l'application
ARG APP_VERSION=0.0.0
LABEL version="${APP_VERSION}"
LABEL maintainer="HUBapp Template"

# Créer le dossier SSL
RUN mkdir -p /etc/nginx/ssl

# Copier les configurations nginx (HTTP et HTTPS)
COPY nginx.conf /etc/nginx/conf.d/default.conf
COPY nginx-ssl.conf /etc/nginx/nginx-ssl.conf.template
# Snippet headers sécurité (templates/, PAS conf.d/ : auto-inclusion http sinon)
COPY security-headers.conf /etc/nginx/templates/security-headers.conf

# Copier l'entrypoint
COPY frontend/docker-entrypoint.sh /docker-entrypoint.sh
RUN chmod +x /docker-entrypoint.sh

# Copier les fichiers buildés depuis le stage builder
COPY --from=builder /app/dist /usr/share/nginx/html

# === Durcissement (audit sécurité #21) — pattern HUB_base/frontend ===
# Conteneur 100% non-root : nginx tourne en utilisateur "nginx" (uid 101).
RUN chown -R nginx:nginx /var/cache/nginx /var/log/nginx /etc/nginx/conf.d && \\
    touch /var/run/nginx.pid && chown nginx:nginx /var/run/nginx.pid

USER nginx

# Exposer les ports HTTP et HTTPS
EXPOSE 80 443

ENTRYPOINT ["/docker-entrypoint.sh"]
'''

DOCKER_COMPOSE = '''# ============================================================
# Docker Compose — __NAME__ (__slug__)
# App fine sur socle POULIDOR (pattern canari, cf. docs/REFERENCE-APP-FINE.md)
# ============================================================
# Usage:
#   docker compose up -d         # Démarrer
#   docker compose down          # Arrêter
#   docker compose logs -f api   # Voir les logs API
# NB : créer .env depuis .env.example (scripts/update_env.py) AVANT
# config/build — les variables obligatoires (syntaxe deux-points-point-d'interrogation)
# l'exigent.
# ============================================================

services:
  # === BASE DE DONNÉES ===
  postgres:
    image: postgres:15-alpine
    container_name: ${APP_SLUG:-__slug__}-postgres
    environment:
      POSTGRES_USER: ${POSTGRES_USER:-app_user}
      POSTGRES_PASSWORD: ${POSTGRES_PASSWORD:-app_password}
      POSTGRES_DB: ${POSTGRES_DB:-app_db}
      # Port interne du serveur PostgreSQL, piloté par POSTGRES_PORT (.env).
      PGPORT: ${POSTGRES_PORT:-5432}
      TZ: UTC
    volumes:
      - postgres_data:/var/lib/postgresql/data
    healthcheck:
      test: ["CMD-SHELL", "pg_isready -U ${POSTGRES_USER:-app_user} -d ${POSTGRES_DB:-app_db}"]
      interval: 5s
      timeout: 5s
      retries: 5
    deploy:
      resources:
        limits:
          memory: 512M
    logging:
      driver: "json-file"
      options:
        max-size: "10m"
        max-file: "3"
    networks:
      - app-network
    restart: unless-stopped
    # === Durcissement (audit sécurité #21) ===
    security_opt:
      - no-new-privileges:true
    cap_drop:
      - ALL
    cap_add:
      # postgres démarre en root puis bascule sur l'utilisateur postgres
      - CHOWN
      - DAC_OVERRIDE
      - FOWNER
      - SETGID
      - SETUID

  # === API BACKEND ===
  api:
    build:
      context: .
      dockerfile: Dockerfile.backend
      args:
        - APP_VERSION=${APP_VERSION:-0.0.0}
        # Image socle sur laquelle l'app fine est construite
        # (Dockerfile.backend : FROM poulidor/socle-api:${SOCLE_VERSION}).
        - SOCLE_VERSION=${APP_SOCLE_VERSION:?APP_SOCLE_VERSION manquant — lancez `make update-env` (fusionne .env.example dans .env)}
    container_name: ${APP_SLUG:-__slug__}-api
    environment:
      - APP_SLUG=${APP_SLUG}
      - APP_NAME=${APP_NAME}
      - APP_DESCRIPTION=${APP_DESCRIPTION}
      # APP_HOST : auto-détecté au démarrage si vide
      - APP_HOST=${APP_HOST:-}
      - API_PORT=${API_PORT}
      - FRONTEND_PORT=${FRONTEND_PORT}
      - HTTPS_ENABLED=${HTTPS_ENABLED:-false}
      - FRONTEND_HTTPS_PORT=${FRONTEND_HTTPS_PORT:-}
      - HUB_HOST=${HUB_HOST}
      - HUB_INTERNAL_HOST=${HUB_INTERNAL_HOST:-}
      - HUB_API_PORT=${HUB_API_PORT:-8000}
      - HUB_FRONTEND_PORT=${HUB_FRONTEND_PORT:-80}
      - HUB_INSTANCE_ID=${HUB_INSTANCE_ID:-}
      - POSTGRES_HOST=${APP_SLUG:-__slug__}-postgres
      - POSTGRES_PORT=${POSTGRES_PORT:-5432}
      - POSTGRES_USER=${POSTGRES_USER}
      - POSTGRES_PASSWORD=${POSTGRES_PASSWORD}
      - POSTGRES_DB=${POSTGRES_DB}
      - DEBUG=${DEBUG:-false}
      - IS_SHARED=${IS_SHARED:-false}
      - UPLOADS_DIR=/app/uploads
      # Répertoire ssl/ vu de cert_sync.py (volume partagé ./ssl:/app/ssl).
      - SSL_DIR=/app/ssl
      # Métier __slug__ — lu au boot via register_settings_extra
      # (backend/main.py, socle >= 2.22.4).
      - ITEMS_MAX_NAME_LENGTH=${ITEMS_MAX_NAME_LENGTH:-__ITEMS_MAX_NAME_LENGTH__}
    volumes:
      - uploads_data:/app/uploads
      # Partagé avec le frontend (./ssl:/etc/nginx/ssl) — cert_sync.py.
      - ./ssl:/app/ssl
    ports:
      - "${API_PORT:-__API_PORT__}:8000"
    depends_on:
      postgres:
        condition: service_healthy
    networks:
      - app-network
    # Permet de résoudre host.docker.internal vers l'IP de l'hôte
    extra_hosts:
      - "host.docker.internal:host-gateway"
    restart: unless-stopped
    deploy:
      resources:
        limits:
          memory: 512M
    logging:
      driver: "json-file"
      options:
        max-size: "10m"
        max-file: "3"
    healthcheck:
      test: ["CMD-SHELL", "curl -sf http://localhost:8000/api/health"]
      interval: 30s
      timeout: 10s
      retries: 3
    # === Durcissement (audit sécurité #21) ===
    # L'image socle tourne en USER appuser et écoute sur 8000.
    security_opt:
      - no-new-privileges:true
    cap_drop:
      - ALL

  # === FRONTEND ===
  frontend:
    build:
      context: .
      dockerfile: Dockerfile.frontend
      # Sources du socle frontend (HUBsocle) : montées comme contexte `socle`
      # puis copiées en /socle/frontend par le Dockerfile (résout la dep
      # file:../socle/frontend de package.json, réifiée en symlink par npm).
      # Chemin CALCULÉ par INITIALISE v2 relatif à CE docker-compose.yml —
      # ne jamais le deviner à la main.
      additional_contexts:
        socle: __SOCLE_RELPATH__
      args:
        - APP_VERSION=${APP_VERSION:-0.0.0}
        - VITE_API_PORT=${API_PORT:-__API_PORT__}
        - VITE_HUB_API_PORT=${HUB_API_PORT:-8000}
        - VITE_HUB_FRONTEND_PORT=${HUB_FRONTEND_PORT:-80}
        - VITE_APP_SLUG=${APP_SLUG:-__slug__}
    container_name: ${APP_SLUG:-__slug__}-frontend
    environment:
      - APP_SLUG=${APP_SLUG:-__slug__}
      - FRONTEND_PORT=${FRONTEND_PORT:-__FRONTEND_PORT__}
      - FRONTEND_HTTPS_PORT=${FRONTEND_HTTPS_PORT:-}
      - HTTPS_ENABLED=${HTTPS_ENABLED:-false}
      - HUB_HOST=${HUB_HOST}
      - HUB_API_PORT=${HUB_API_PORT:-8000}
      - APP_HOST=${APP_HOST:-}
    ports:
      - "${FRONTEND_PORT:-__FRONTEND_PORT__}:80"
      # Mapping HTTPS spécifique à cette app (nginx-ssl.conf + entrypoint front).
      - "${FRONTEND_HTTPS_PORT:?FRONTEND_HTTPS_PORT must be set in .env (expected FRONTEND_PORT + 1)}:443"
    volumes:
      - ./ssl:/etc/nginx/ssl:ro
    depends_on:
      - api
    networks:
      - app-network
    # Utiliser le nom 'backend' pour le proxy nginx (voir nginx-ssl.conf)
    links:
      - api:backend
    restart: unless-stopped
    deploy:
      resources:
        limits:
          memory: 512M
    logging:
      driver: "json-file"
      options:
        max-size: "10m"
        max-file: "3"
    healthcheck:
      test: ["CMD-SHELL", "curl -sf http://localhost:80/ || exit 1"]
      interval: 30s
      timeout: 10s
      retries: 3
    # === Durcissement (audit sécurité #21) ===
    security_opt:
      - no-new-privileges:true
    cap_drop:
      - ALL
    cap_add:
      # Le seul privilège requis est le bind des ports 80/443 (pattern HUB_base).
      - NET_BIND_SERVICE

# === VOLUMES ===
# Noms slug-based : jamais de nom de dossier implicite (collisions inter-apps).
volumes:
  postgres_data:
    name: ${APP_SLUG:-__slug__}-postgres-data
  uploads_data:
    name: ${APP_SLUG:-__slug__}-uploads-data

# === RÉSEAUX ===
networks:
  app-network:
    name: ${APP_SLUG:-__slug__}-network
    driver: bridge
    ipam:
      config:
        # Sous-réseau épinglé (pool APP_SUBNET_POOL 10.50.0.0/16) : le pool
        # Docker par défaut (172.16/12) est saturé et retombe sur
        # 192.168.16.0/20, qui peut chevaucher un réseau existant (VPN, LAN).
        - subnet: ${APP_SUBNET:?APP_SUBNET manquant — cf. .env.example (attribué par INITIALISE v2 ou make sync-env)}
'''

# Service api VARIANTE RUST — substitué au bloc api python par compose_rust()
# (marqueurs stables « # === API BACKEND === » / « # === FRONTEND === »).
# Postgres et frontend : IDENTIQUES au compose python (durcissement inchangé).
# Différences : build depuis la RACINE de l'app (context: ., Dockerfile.backend
# dataplane — COPY préfixées backend/, depends.yaml embarqué ; parité
# template), APP_VERSION en ARG — pas d'image socle ; le reste (healthcheck
# /api/health, 512M, cap_drop ALL, no-new-privileges, depends postgres
# healthy, volumes, ports) inchangé.
COMPOSE_API_SERVICE_RUST = '''  # === API BACKEND (Rust — crate __slug__, hub-client embarqué) ===
  api:
    build:
      context: .
      dockerfile: Dockerfile.backend
      args:
        - APP_VERSION=${APP_VERSION:-0.0.0}
    container_name: ${APP_SLUG:-__slug__}-api
    environment:
      - APP_SLUG=${APP_SLUG}
      - APP_NAME=${APP_NAME}
      - APP_DESCRIPTION=${APP_DESCRIPTION}
      # APP_HOST : auto-détecté au démarrage si vide
      - APP_HOST=${APP_HOST:-}
      - API_PORT=${API_PORT}
      - FRONTEND_PORT=${FRONTEND_PORT}
      - HTTPS_ENABLED=${HTTPS_ENABLED:-false}
      - FRONTEND_HTTPS_PORT=${FRONTEND_HTTPS_PORT:-}
      - HUB_HOST=${HUB_HOST}
      - HUB_INTERNAL_HOST=${HUB_INTERNAL_HOST:-}
      - HUB_API_PORT=${HUB_API_PORT:-8000}
      - HUB_FRONTEND_PORT=${HUB_FRONTEND_PORT:-80}
      - HUB_INSTANCE_ID=${HUB_INSTANCE_ID:-}
      - POSTGRES_HOST=${APP_SLUG:-__slug__}-postgres
      - POSTGRES_PORT=${POSTGRES_PORT:-5432}
      - POSTGRES_USER=${POSTGRES_USER}
      - POSTGRES_PASSWORD=${POSTGRES_PASSWORD}
      - POSTGRES_DB=${POSTGRES_DB}
      - DEBUG=${DEBUG:-false}
      - IS_SHARED=${IS_SHARED:-false}
      # Version socle ciblée — exposée par /api/health et /api/version
      # (parité SOCLE_VERSION du template Python).
      - APP_SOCLE_TARGET=${APP_SOCLE_TARGET:-}
      - UPLOADS_DIR=/app/uploads
      # Répertoire ssl/ vu du socle (volume partagé ./ssl:/app/ssl) ;
      # cert_sync hors périmètre v1 de la variante Rust.
      - SSL_DIR=/app/ssl
      # Métier __slug__ — lu au boot via hub_client.config (Config extra).
      - ITEMS_MAX_NAME_LENGTH=${ITEMS_MAX_NAME_LENGTH:-__ITEMS_MAX_NAME_LENGTH__}
    volumes:
      - uploads_data:/app/uploads
      # Partagé avec le frontend (./ssl:/etc/nginx/ssl) — cert_sync (v1 : réservé).
      - ./ssl:/app/ssl
    ports:
      - "${API_PORT:-__API_PORT__}:8000"
    depends_on:
      postgres:
        condition: service_healthy
    networks:
      - app-network
    # Permet de résoudre host.docker.internal vers l'IP de l'hôte
    extra_hosts:
      - "host.docker.internal:host-gateway"
    restart: unless-stopped
    deploy:
      resources:
        limits:
          memory: 512M
    logging:
      driver: "json-file"
      options:
        max-size: "10m"
        max-file: "3"
    healthcheck:
      test: ["CMD-SHELL", "curl -sf http://localhost:8000/api/health"]
      interval: 30s
      timeout: 10s
      retries: 3
    # === Durcissement (audit sécurité #21) — binaire non-root, port 8000 ===
    security_opt:
      - no-new-privileges:true
    cap_drop:
      - ALL

'''


def compose_rust(tokens: dict[str, str]) -> str:
    """Compose rust : compose python dont le service api est remplacé par
    la variante Rust (marqueurs stables du template — toute dérive du
    template fait échouer la génération bruyamment, jamais silencieusement)."""
    base = render(DOCKER_COMPOSE, tokens)
    start = base.index("  # === API BACKEND ===")
    end = base.index("  # === FRONTEND ===")
    return base[:start] + render(COMPOSE_API_SERVICE_RUST, tokens) + base[end:]

ENV_EXAMPLE = '''# ============================================================
# Configuration — __NAME__ (__slug__)
# Généré par INITIALISE v2 (socle __SOCLE_VERSION__)
# ============================================================
# Copier ce fichier vers .env (ou lancer scripts/update_env.py) et adapter

# === OBLIGATOIRE ===
# Identifiant unique de l'application (sans espaces, minuscules)
APP_SLUG=__slug__
APP_NAME=__NAME__
APP_DESCRIPTION=__DESCRIPTION__

# === VERSION ===
# Synchronisé automatiquement depuis le fichier VERSION par `scripts/bump_version.py`
APP_VERSION=0.1.0

# === SOCLE POULIDOR ===
# Version de l'image socle sur laquelle l'app est construite :
# Dockerfile.backend -> FROM poulidor/socle-api:${APP_SOCLE_VERSION}
# Fusionnée dans .env par scripts/update_env.py — ne pas retirer.
APP_SOCLE_VERSION=__SOCLE_VERSION__

# === PORTS ===
# Valeurs détectées libres par INITIALISE v2 (sweep socket 127.0.0.1).
API_PORT=__API_PORT__
FRONTEND_PORT=__FRONTEND_PORT__
# Port HTTPS du frontend (= FRONTEND_PORT + 1, requis par docker-compose.yml)
FRONTEND_HTTPS_PORT=__FRONTEND_HTTPS_PORT__

# === RÉSEAU DOCKER ===
# Sous-réseau Docker de l'app (CIDR) — détecté libre par INITIALISE v2
# (sweep docker network inspect 10.50.1-99). Obligatoire pour le réseau
# app-network : le pool Docker par défaut est saturé et retomberait sur
# 192.168.16.0/20, en conflit avec un réseau existant (VPN, LAN).
APP_SUBNET=__SUBNET__

# === HTTPS ===
# Activer le mode HTTPS (nécessite les certificats dans ssl/)
# Pour générer les certificats: ./scripts/generate-ssl.sh
HTTPS_ENABLED=false

# === HOST DE CETTE APPLICATION ===
# IP ou hostname par lequel cette application sera accessible.
# Vide -> auto-détecté au démarrage (entrypoint backend).
APP_HOST=

# === HUB ===
# IP/hostname du serveur Hub. Synchronisée automatiquement par `make sync-env`
# (découverte via GET /api/config/hub-host) ou `make sync-hub-host`.
HUB_HOST=192.0.2.10
# Host interne utilisé par le backend pour joindre le Hub depuis Docker.
# Laisser vide pour utiliser HUB_HOST (recommandé si tout est sur le même serveur).
HUB_INTERNAL_HOST=
HUB_API_PORT=8000
HUB_FRONTEND_PORT=80
# ID d'instance Hub (multi-instances) — laisser vide en mono-instance.
HUB_INSTANCE_ID=

# === BASE DE DONNÉES ===
POSTGRES_HOST=__slug__-postgres
# Port INTERNE de PostgreSQL (conteneur). Reste 5432 sauf conflit réseau.
POSTGRES_PORT=5432
POSTGRES_USER=app_user
POSTGRES_PASSWORD=app_password_secure_123
POSTGRES_DB=app_db

# === ENVIRONNEMENT ===
DEBUG=false

# Endpoints démo (tests, test-data) — désactivés par défaut en production
ENABLE_DEMO_ENDPOINTS=false

# === M2M (MACHINE-TO-MACHINE) ===
# Si true, d'autres applications pourront accéder à cette app via tokens M2M
IS_SHARED=false

# === CORS (OPTIONNEL) ===
# Liste d'origines autorisées séparées par des virgules
# CORS_ORIGINS=http://localhost:__FRONTEND_PORT__

# === MÉTIER __slug__ ===
# Lu au boot via register_settings_extra (backend/main.py, socle >= 2.22.4)
ITEMS_MAX_NAME_LENGTH=__ITEMS_MAX_NAME_LENGTH__
'''

CHANGELOG = '''# Changelog - __NAME__

Historique des modifications de l'application.

Format basé sur [Keep a Changelog](https://keepachangelog.com/fr/1.0.0/),
et ce projet adhère au [Semantic Versioning](https://semver.org/lang/fr/).

---

## [0.1.0] - __DATE__

### ⚡ Création

- App fine générée par INITIALISE v2 — socle __SOCLE_VERSION__
  (pattern canari, cf. HUBsocle/docs/REFERENCE-APP-FINE.md).
- CRUD `/api/items` : `require_role("user")`, filtrage owner, commits
  explicites en fin de handler d'écriture (socle 2.22.5).
- Garde métier `ITEMS_MAX_NAME_LENGTH` via `register_settings_extra` (-> 422).
- Tests backend : 7 tests dont le test 2-sessions (visibilité commit explicite).
'''

GITIGNORE_APPEND = '''
# Symlink dev vers le socle (INITIALISE v2 — cf. docs/REFERENCE-APP-FINE.md)
socle
'''

# ==================================================================
# VARIANTE RUST (--backend rust) — backend = crate __slug__ + hub-client
# embarqué (copie récursive rust/hub-client, miroir HUBsocle/rust/
# app-skeleton). Le frontend est inchangé.
# ==================================================================

# Bloc SOCLE du .env.example : rust = PAS d'image socle (pas d'APP_SOCLE_
# VERSION) — APP_SOCLE_TARGET (parité) + APP_HUB_CLIENT_VERSION (alignée par
# scripts/sync_hub_client.py) + BACKEND_KIND.
ENV_SOCLE_BLOCK_PY = '''# === SOCLE POULIDOR ===
# Version de l'image socle sur laquelle l'app est construite :
# Dockerfile.backend -> FROM poulidor/socle-api:${APP_SOCLE_VERSION}
# Fusionnée dans .env par scripts/update_env.py — ne pas retirer.
APP_SOCLE_VERSION=__SOCLE_VERSION__'''

ENV_SOCLE_BLOCK_RUST = '''# === SOCLE POULIDOR (backend Rust) ===
# hub-client embarqué (backend/hub-client) — parité avec le socle Python ;
# matrice de compatibilité : HUBsocle/rust/CHANGELOG.md.
APP_SOCLE_TARGET=__SOCLE_VERSION__
# Version de hub-client embarquée — alignée par scripts/sync_hub_client.py
# sur backend/hub-client/Cargo.toml (make sync-env).
APP_HUB_CLIENT_VERSION=__HUB_CLIENT_VERSION__
# Type de backend (lu par le config du hub-client ; Dockerfile rust).
BACKEND_KIND=rust'''

# Corps CHANGELOG rust (miroir du jeu canari adapté backend Rust).
CHANGELOG_BODY_PY = '''- App fine générée par INITIALISE v2 — socle __SOCLE_VERSION__
  (pattern canari, cf. HUBsocle/docs/REFERENCE-APP-FINE.md).
- CRUD `/api/items` : `require_role("user")`, filtrage owner, commits
  explicites en fin de handler d'écriture (socle 2.22.5).
- Garde métier `ITEMS_MAX_NAME_LENGTH` via `register_settings_extra` (-> 422).
- Tests backend : 7 tests dont le test 2-sessions (visibilité commit explicite).'''

CHANGELOG_BODY_RUST = '''- App fine générée par INITIALISE v2 — backend Rust (hub-client embarqué,
  parité socle __SOCLE_VERSION__, cf. HUBsocle/docs/REFERENCE-APP-FINE.md).
- CRUD `/api/items` sur table `app_items` (id uuid4, `name`, owner,
  created_at) : 4 endpoints owner-cloisonnés (POST / GET liste / GET {id} /
  DELETE), `require_role("user")` partout, sans PUT ; liste = tableau nu
  ordonné created_at DESC.
- Garde métier `ITEMS_MAX_NAME_LENGTH` via Config (-> 422 « Nom trop
  long : n caractères (maximum m) »).
- Tests backend : miroir canari dans HUBsocle/rust/app-skeleton + suite
  de contrat backend-agnostique (HUBsocle/tests/contract) — non embarqués
  dans l'app générée.'''

# .env.example / CHANGELOG / README rust = templates python avec les blocs
# ci-dessus substitués (transforms ancrés — toute dérive du template python
# est visible à la génération suivante).
ENV_EXAMPLE_HEADER_PY = "# Généré par INITIALISE v2 (socle __SOCLE_VERSION__)"
ENV_EXAMPLE_HEADER_RUST = ("# Généré par INITIALISE v2 (socle __SOCLE_VERSION__, "
                           "backend Rust hub-client __HUB_CLIENT_VERSION__)")


def _replace_or_fail(text: str, old: str, new: str, what: str) -> str:
    """Transform ancré : ancre absente → erreur (template python dérivé).
    Jamais de substitution silencieuse."""
    if old not in text:
        fail(f"template {what} : ancre introuvable (template python modifié ?)", 1)
    return text.replace(old, new)


def env_example_rust(tokens: dict[str, str]) -> str:
    base = _replace_or_fail(ENV_EXAMPLE, ENV_EXAMPLE_HEADER_PY,
                            ENV_EXAMPLE_HEADER_RUST, ".env.example (header)")
    base = _replace_or_fail(base, ENV_SOCLE_BLOCK_PY, ENV_SOCLE_BLOCK_RUST,
                            ".env.example (bloc socle)")
    return render(base, tokens)


def changelog_rust(tokens: dict[str, str]) -> str:
    return render(
        _replace_or_fail(CHANGELOG, CHANGELOG_BODY_PY, CHANGELOG_BODY_RUST,
                         "CHANGELOG.md (corps)"),
        tokens)


def readme_rust(tokens: dict[str, str]) -> str:
    return render(
        _replace_or_fail(
            README,
            "- API : `http://localhost:__API_PORT__` (FastAPI, CRUD `/api/items`)",
            "- API : `http://localhost:__API_PORT__` (backend Rust, CRUD `/api/items`)",
            "README.md (ligne API)"),
        tokens)


# Crate backend générée (backend/Cargo.toml) : mêmes dépendances que le
# squelette de référence app-skeleton (src copiées à l'identique) ; sans
# [dev-dependencies] — les tests vivent dans HUBsocle/rust/app-skeleton.
BACKEND_RUST_CARGO_TOML = '''# __NAME__ — backend Rust de l'app fine (généré par INITIALISE v2).
# Contrat Hub : hub-client embarqué (path dep backend/hub-client) — parité
# stricte avec le socle Python ; matrice : HUBsocle/rust/CHANGELOG.md.
[package]
name = "__slug__"
version = "0.1.0"
edition = "2021"
license = "AGPL-3.0-or-later"
description = "__DESCRIPTION__"

[dependencies]
hub-client = { path = "hub-client" }
axum = "0.8"
tokio = { version = "1", features = ["macros", "rt-multi-thread", "net", "signal", "sync", "time"] }
serde = { version = "1", features = ["derive"] }
serde_json = "1"
chrono = "0.4"
tracing = "0.1"
num_cpus = "1"
# id VARCHAR(36) uuid4 (miroir str(uuid.uuid4()) du template).
uuid = { version = "1", features = ["v4"] }
sqlx = { version = "0.8", default-features = false, features = [
    "runtime-tokio",
    "tls-rustls",
    "postgres",
    "chrono",
    "macros",
] }

[profile.release]
lto = "thin"
strip = true
'''

# scripts/sync_hub_client.py — miroir scripts/sync_socle_version.py (apps
# python) : aligne APP_HUB_CLIENT_VERSION sur la crate hub-client embarquée.
SYNC_HUB_CLIENT_SCRIPT = '''#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""
Aligne APP_HUB_CLIENT_VERSION sur la crate hub-client embarquée.

App Rust : backend/Cargo.toml dépend de backend/hub-client (copie embarquée
par INITIALISE v2, parité hub_socle). Après une migration de template
(nouvelle version de hub-client), le .env doit suivre — sinon l'app prétend
tourner sur une version du contrat Hub différente de celle compilée (drift
silencieux de la matrice de compatibilité).

Appelé par `make sync-env` (donc make build / make up / make dev).
Miroir de scripts/sync_socle_version.py (apps python).

Sécurités :
- backend/hub-client/Cargo.toml absent ou illisible → exit 1 ACTIONNABLE ;
- .env absent → no-op silencieux (premier démarrage : update_env.py s'en
  charge, et .env.example porte déjà la version courante) ;
- idempotent : aucune écriture si déjà aligné ;
- divergence → .env réaligné + exit 1 avec message ACTIONNABLE : la
  PREMIÈRE commande échoue explicitement (rebuild de l'image api requis —
  le binaire embarque l'ancienne crate), la suivante passe (.env déjà
  aligné). Jamais de drift silencieux.
"""
import re
import sys
from pathlib import Path

APP_DIR = Path(__file__).resolve().parents[1]
ENV_PATH = APP_DIR / ".env"
CRATE_TOML = APP_DIR / "backend" / "hub-client" / "Cargo.toml"
ENV_KEY = "APP_HUB_CLIENT_VERSION"


def crate_version() -> str | None:
    """Version de la crate hub-client embarquée ([package] version="X.Y.Z")."""
    try:
        content = CRATE_TOML.read_text(encoding="utf-8")
    except OSError:
        return None
    match = re.search(r'^version\\s*=\\s*"(\\d+\\.\\d+\\.\\d+)"', content, re.MULTILINE)
    return match.group(1) if match else None


def set_env_value(key: str, value: str) -> None:
    """Remplace (ou ajoute en fin) la ligne key=value du .env."""
    lines = ENV_PATH.read_text(encoding="utf-8").splitlines()
    for i, line in enumerate(lines):
        if line.startswith(f"{key}="):
            lines[i] = f"{key}={value}"
            break
    else:
        lines.append(f"{key}={value}")
    ENV_PATH.write_text("\\n".join(lines) + "\\n", encoding="utf-8")


def main() -> int:
    version = crate_version()
    if version is None:
        print(
            f"❌ Version de hub-client illisible : {CRATE_TOML}\\n"
            f"   → backend/hub-client doit être la copie embarquée par "
            f"INITIALISE v2 (--backend rust).",
            file=sys.stderr,
        )
        return 1

    if not ENV_PATH.exists():
        # Pas de .env encore (premier démarrage) — pas notre rôle.
        return 0

    current = None
    for line in ENV_PATH.read_text(encoding="utf-8").splitlines():
        if line.startswith(f"{ENV_KEY}="):
            current = line.split("=", 1)[1].strip()
            break

    if current == version:
        return 0

    set_env_value(ENV_KEY, version)
    print(
        f"🔄 {ENV_KEY}: {current or '(absent)'} → {version} (hub-client embarqué)\\n"
        f"ℹ️  Version alignée dans .env — rebuild de l'image api requis : "
        f"relancez la commande (make build / make up)."
    )
    return 1


if __name__ == "__main__":
    sys.exit(main())
'''

# Patch Makefile post-copy_infra (le Makefile vient du template, READ-ONLY) :
# patterns EXACTS du template — motif absent → warning (template évolué),
# jamais de patch silencieux. bump-* inchangés (VERSION source unique).
BACKEND_PATCHES = {
    "rust": [
        # sync-env : aligner APP_HUB_CLIENT_VERSION (hub-client embarqué)
        # au lieu d'APP_SOCLE_VERSION (image socle python).
        (
            '\t@python3 scripts/sync_socle_version.py || { echo "❌ Alignement socle requis — cf. message ci-dessus"; exit 1; }\n',
            '\t@python3 scripts/sync_hub_client.py || { echo "❌ Alignement hub-client requis — cf. message ci-dessus"; exit 1; }\n',
        ),
        # test / test-docker → cargo test (pas de pytest côté Rust) ;
        # check fraîcheur image supprimé de test-docker (l'image runtime ne
        # porte pas de toolchain de test).
        (
            "test: ## Lancer les tests pytest sur l'hôte (SQLite en mémoire, rapide, parallèle)\n"
            "\tcd backend && python3 -m pytest -n $(XDIST_WORKERS) -v\n",
            "test: ## Lancer les tests backend (cargo test)\n"
            "\tcd backend && cargo test\n",
        ),
        (
            "test-docker: ensure-api-fresh ## Lancer pytest dans le conteneur api (env Docker, image runtime)\n"
            "\t# --user 1000 (appuser) : le conteneur démarre en root sans DAC_OVERRIDE,\n"
            "\t# /app/storage (lock d'enregistrement) appartient à appuser → PermissionError sinon.\n"
            "\t$(COMPOSE) exec --user 1000 api python -m pytest -n $(XDIST_WORKERS) -v\n",
            "test-docker: ## Backend Rust : cargo test (l'image runtime ne contient pas de toolchain de test)\n"
            "\tcd backend && cargo test\n",
        ),
        # Sibling test targets : même intention (aucune cible pytest cassée
        # dans l'app générée).
        (
            "test-seq: ## Tests pytest séquentiels (debug flaky / ordre-dépendant)\n"
            "\tcd backend && python3 -m pytest -v\n",
            "test-seq: ## Tests backend séquentiels (debug flaky / ordre-dépendant)\n"
            "\tcd backend && cargo test -- --test-threads=1\n",
        ),
        (
            "test-docker-cov: ensure-api-fresh ## Pytest + couverture dans le conteneur api\n"
            "\t$(COMPOSE) exec --user 1000 api python -m pytest -n $(XDIST_WORKERS) --cov=. --cov-report=term-missing -v\n",
            "test-docker-cov: ## Couverture : non câblée backend Rust v1 (cargo test uniquement)\n"
            "\t@echo \"Coverage Rust non supporté en v1 — lancez : cd backend && cargo test\" && exit 1\n",
        ),
        (
            "test-cov: ## Lancer les tests avec couverture (hôte)\n"
            "\tcd backend && python3 -m pytest -n $(XDIST_WORKERS) --cov=. --cov-report=html -v\n",
            "test-cov: ## Couverture : non câblée backend Rust v1 (cargo test uniquement)\n"
            "\t@echo \"Coverage Rust non supporté en v1 — lancez : cd backend && cargo test\" && exit 1\n",
        ),
    ],
}


def gitignore_append(backend: str) -> str:
    """Append .gitignore : symlink dev socle (+ target/ Cargo en mode rust)."""
    text = GITIGNORE_APPEND
    if backend == "rust":
        text += "\n# Build Cargo (backend Rust — target/ jamais commité)\nbackend/target/\n"
    return text


def dockerignore_append(backend: str) -> str:
    """Append .dockerignore (contexte de build = racine de l'app, les deux
    backends) : backend/target/ en mode rust — un `cargo test` local ne doit
    pas envoyer des Go d'artefacts au daemon. Rien en python."""
    if backend == "rust":
        return "\n# Artefacts Cargo locaux (contexte Docker = racine de l'app)\nbackend/target/\n"
    return ""


def embedded_hub_client_version() -> str:
    """Version de la crate hub-client embarquée (source : rust/hub-client/
    Cargo.toml — la copie backend/hub-client porte la même). Drift → la
    génération échoue (jamais de .env.example avec une version fantaisiste)."""
    toml = SOCLE_ROOT / "rust" / "hub-client" / "Cargo.toml"
    try:
        match = re.search(r'^version\s*=\s*"(\d+\.\d+\.\d+)"',
                          toml.read_text(encoding="utf-8"), re.MULTILINE)
    except OSError:
        match = None
    if not match:
        fail(f"Version hub-client illisible : {toml} — variante rust incomplète ?", 1)
    return match.group(1)


def rust_backend_files(tokens: dict[str, str], warnings: list[str]) -> dict[str, str]:
    """Crate backend : sources copiées depuis le squelette de référence
    HUBsocle/rust/app-skeleton (source de vérité UNIQUE — jamais de
    duplication de items.rs/main.rs). Le nom de crate `app-skeleton` est
    substitué par le slug. Tests absents (ils vivent dans HUBsocle/rust)."""
    skeleton = SOCLE_ROOT / "rust" / "app-skeleton"
    slug = tokens["__slug__"]
    files: dict[str, str] = {
        "backend/Cargo.toml": render(BACKEND_RUST_CARGO_TOML, tokens),
        "scripts/sync_hub_client.py": SYNC_HUB_CLIENT_SCRIPT,
    }
    for rel in ["src/main.rs", "src/lib.rs", "src/items.rs",
                "migrations/001_create_items.sql"]:
        src = skeleton / rel
        if not src.is_file():
            warnings.append(f"squelette rust absent (ignoré) : rust/app-skeleton/{rel}")
            continue
        content = src.read_text(encoding="utf-8")
        # Identité : mentions littérales du squelette → slug (docstrings) ;
        # identifiant Rust self-reference (`use app_skeleton::…` dans
        # main.rs) → slug en snake_case (identificateur de crate générée).
        content = content.replace("app-skeleton", slug)
        content = content.replace("app_skeleton", slug.replace("-", "_"))
        files[f"backend/{rel}"] = content
    return files

README = '''# __NAME__

__DESCRIPTION__

App fine générée par **INITIALISE v2** — socle POULIDOR `__SOCLE_VERSION__`.

- API : `http://localhost:__API_PORT__` (FastAPI, CRUD `/api/items`)
- Front : `http://localhost:__FRONTEND_PORT__` (React + @poulidor/hub-socle)

## Démarrage

```bash
cd frontend && npm install && npm run build && cd ..
printf 'APP_VERSION=0.1.0\\n' > .env && python3 scripts/update_env.py
docker compose build && docker compose up -d
curl http://localhost:__API_PORT__/api/health
```

Référence du pattern : `HUBsocle/docs/REFERENCE-APP-FINE.md`.
'''

# Certificat Hub (schéma hub.poulidor/v1 — HUB_base/hub/app/hub_app_manifest.py) :
# sans lui l'app est invisible du catalogue « Apps GitHub » du Hub et refusée à
# l'ajout par l'UI (422). Contrat : metadata.name 1-100, slug ^[a-z0-9-]+$,
# description ≤ 300, spec.type ∈ business|infra|tool. Parité avec le manifeste
# du INITIALISE du template (update_hub_app_manifest). Les scalaires name /
# description arrivent déjà quotés (json.dumps → double quotes YAML) : un nom
# contenant `:` / `#` / guillemets ne peut pas casser le YAML.
HUB_APP_MANIFEST = '''# ─────────────────────────────────────────────────────────────
# Certificat Hub — déclare ce projet comme application Hub.
#
# Requis pour apparaître dans le catalogue « Apps GitHub » du Hub et pouvoir
# y être déployé (schéma hub.poulidor/v1). Généré par INITIALISE v2 ;
# le champ repository (optionnel) est cross-checké par le Hub avec l'URL du
# dépôt — le renseigner après création du dépôt GitHub s'il est commenté.
# ─────────────────────────────────────────────────────────────
apiVersion: hub.poulidor/v1
kind: HubApp
metadata:
  name: __MANIFEST_NAME__
  slug: __slug__
  description: __MANIFEST_DESCRIPTION__
  __REPOSITORY_LINE__
spec:
  type: business
  healthCheck: /api/health
'''

# Dépendances inter-apps — copie FIDÈLE de HUBapp_TEMPLATE_base/depends.yaml
# (en-tête documenté + `depends_on: []`). Constante inline plutôt que copie du
# template : le fichier existe TOUJOURS (un `COPY depends.yaml` Docker dont la
# source manque fait échouer le build). Le socle le cherche dans backend/ puis
# à la racine /app ; la crate hub-client le lit au CWD (/app).
DEPENDS_YAML = '''# ============================================================
# Dépendances inter-apps de cette application
# ============================================================
# Déclaré au Hub à chaque register par le socle
# (hub_client._push_deps_to_hub, best-effort) — alimente le
# dashboard dépendances du Hub (table app_dependencies).
#
# ⚠️ Voyage avec git ET doit être dans l'image : le Dockerfile.backend
# fait `COPY depends.yaml /app/depends.yaml` (le socle le cherche dans
# backend/ puis à la racine /app).
#
# ⚠️ Slugs : TOUJOURS le slug RÉEL au registre du Hub (vérifier par
# discovery dans le conteneur : hub_client.discover_services()).
# La résolution par préfixe du socle (resolve_service_slug) ne retient
# que les candidats « {base}- » tiret inclus — ex. « exemple-app » ne
# peut jamais résoudre vers « exemple-apps ». Règle : le slug de base
# déclaré ici = le slug exact partagé ; resolve_service_slug ne sert
# qu'aux suffixes d'environnement (-ws en atelier).
#
# Format :
# depends_on:
#   - slug: mon-app               # slug exact partagé par l'app cible
#     note: "Ce que l'app en fait (endpoint(s) appelé(s), usage)"
#
# Cette app démo n'appelle aucun autre service :
depends_on: []
'''

GIT_COMMIT_MSG = "feat: __slug__ 0.1.0 — app fine sur socle __SOCLE_VERSION__ (INITIALISE v2)"

MONTHS_FR = ["janvier", "février", "mars", "avril", "mai", "juin", "juillet",
             "août", "septembre", "octobre", "novembre", "décembre"]


# ==================================================================
# HELPERS
# ==================================================================

def fail(msg: str, code: int = 1) -> None:
    print(f"❌ {msg}", file=sys.stderr)
    sys.exit(code)


def render(template: str, tokens: dict[str, str]) -> str:
    """Substitution de jetons __X__ (fiable avec des braces JS/CSS/Python)."""
    out = template
    for token, value in tokens.items():
        out = out.replace(token, value)
    return out


def fr_date(today: "object") -> str:
    """Date formatée à la française (10 septembre 2026), sans dépendance locale."""
    return f"{today.day} {MONTHS_FR[today.month - 1]} {today.year}"


def _bindable(port: int) -> bool:
    """True si le port peut être bindé sur 127.0.0.1 (socket éphémère)."""
    try:
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
            s.bind(("127.0.0.1", port))
        return True
    except OSError:
        return False


def find_free_port(start: int, end: int, block: int = 1,
                   taken: set[int] | None = None) -> int | None:
    """Premier port libre de [start, end] (bind socket 127.0.0.1 — local uniquement).

    `block` : nombre de ports consécutifs requis libres. Le frontend réserve
    P ET P+1 (port HTTPS = FRONTEND_PORT + 1, requis par docker-compose.yml
    mais bindé plus tard par l'app — un sweep qui ne regarderait que P
    attribuerait à une app B le port HTTPS futur d'une app A).
    `taken` : ports DÉCLARÉS par des apps existantes (APPS/*/.env, cf.
    declared_app_ports) — exclus même s'ils sont libres au bind (une app
    arrêtée ne bind pas ses ports mais les a réservés).

    NB TOCTOU : course classique acceptée (un autre process peut binder
    entre le sweep et le docker compose up) — la vérification finale reste
    le bind réel du conteneur."""
    taken = taken or set()
    # block=2 (frontend : port + HTTPS) : candidats PAIRS seulement, au pas
    # de 2 — les mêmes que l'allocateur du Hub (pas de 2 depuis 4200 ; un
    # souhait impair = PortAllocationConflict → 409 au make sync-env), et
    # dernier candidat + 1 ≤ end. Borne basse impaire (appel direct) : le
    # premier candidat est rendu pair.
    if block == 2 and start % 2:
        start += 1
    step = 2 if block == 2 else 1
    for port in range(start, end + 2 - block, step):
        if any(p in taken for p in range(port, port + block)):
            continue
        if all(_bindable(p) for p in range(port, port + block)):
            return port
    return None


def declared_app_ports(apps_root: Path) -> set[int]:
    """Ports déclarés par les apps existantes — APPS/*/.env ET
    APPS/*/.env.example (une app v2 fraîche ne porte que .env.example, le
    .env naît au make sync-env) : API_PORT, FRONTEND_PORT,
    FRONTEND_HTTPS_PORT. Une valeur vide ou absente est ignorée. Un
    FRONTEND_PORT dont le HTTPS n'est pas déclaré réserve aussi P+1 (le
    compose bindera frontend+1). Chaque fichier est lu une fois, l'union est
    dédupliquée. Ces ports sont réservés pour le sweep même s'ils sont
    libres au bind socket (app arrêtée)."""
    ports: set[int] = set()
    if not apps_root.is_dir():
        return ports
    for env in sorted(apps_root.glob("*/.env")) + sorted(apps_root.glob("*/.env.example")):
        declared: dict[str, int] = {}
        for line in env.read_text(encoding="utf-8", errors="replace").splitlines():
            m = re.match(
                r"^(API_PORT|FRONTEND_PORT|FRONTEND_HTTPS_PORT)=(\d+)\s*$",
                line.strip())
            if m:
                declared[m.group(1)] = int(m.group(2))
        ports.update(declared.values())
        if "FRONTEND_PORT" in declared and "FRONTEND_HTTPS_PORT" not in declared:
            ports.add(declared["FRONTEND_PORT"] + 1)
    return ports


def find_free_subnet() -> str:
    """Premier sous-réseau libre 10.50.N.0/24 (sweep 1-99) via `docker network
    inspect` — requête Docker LOCALE uniquement. Fallback 10.50.40.0/24 avec
    warning si docker est indisponible."""
    taken: set[str] = set()
    docker_ok = False
    try:
        ls = subprocess.run(
            ["docker", "network", "ls", "--format", "{{.Name}}"],
            capture_output=True, text=True, timeout=30,
        )
        if ls.returncode == 0:
            names = [n for n in ls.stdout.split() if n]
            for name in names:
                ins = subprocess.run(
                    ["docker", "network", "inspect", "--format",
                     "{{range .IPAM.Config}}{{.Subnet}} {{end}}", name],
                    capture_output=True, text=True, timeout=30,
                )
                if ins.returncode == 0:
                    docker_ok = True
                    taken.update(ins.stdout.split())
    except (OSError, subprocess.TimeoutExpired):
        pass

    for n in SUBNET_SWEEP:
        cidr = f"10.50.{n}.0/24"
        if cidr not in taken:
            if not docker_ok:
                print(f"⚠️  docker network indisponible — subnet {cidr} non vérifié "
                      f"(à contrôler : docker network ls)", file=sys.stderr)
            return cidr
    print(f"⚠️  Aucun subnet libre trouvé dans 10.50.1-99 — fallback {SUBNET_FALLBACK}",
          file=sys.stderr)
    return SUBNET_FALLBACK


def git_identity_args() -> list[str]:
    """-c user.name/email de secours si aucune identité git n'est configurée
    (scaffold hermétique : le commit ne doit jamais échouer pour ça)."""
    args: list[str] = []
    try:
        who = subprocess.run(["git", "config", "user.name"],
                             capture_output=True, text=True).stdout.strip()
        mail = subprocess.run(["git", "config", "user.email"],
                              capture_output=True, text=True).stdout.strip()
    except OSError:
        who = mail = ""
    if not who:
        args += ["-c", "user.name=INITIALISE v2"]
    if not mail:
        args += ["-c", "user.email=initialise@poulidor.local"]
    return args


def yaml_scalar(value: str) -> str:
    """Quote un scalaire YAML si nécessaire (chemins avec espaces/colons)."""
    if re.search(r"[:#'\"]|\s", value):
        return '"' + value.replace("\\", "\\\\").replace('"', '\\"') + '"'
    return value


def build_files(tokens: dict[str, str], backend: str = "python",
                warnings: list[str] | None = None) -> dict[str, str | None]:
    """Contenus embarqués (dérivés du canari) avec substitutions d'identité.
    Valeur None = fichier géré spécialement (assemblage template + append).
    backend="rust" : backend = crate hub-client (miroir app-skeleton) —
    frontend, infra et fichiers racine inchangés (transforms ancrés)."""
    warnings = warnings if warnings is not None else []
    if backend == "rust":
        files: dict[str, str | None] = {
            "VERSION": "0.1.0\n",
            "CHANGELOG.md": changelog_rust(tokens),
            "README.md": readme_rust(tokens),
            ".env.example": env_example_rust(tokens),
            "docker-compose.yml": compose_rust(tokens),
            "hub-app.yaml": render(HUB_APP_MANIFEST, tokens),
            "depends.yaml": DEPENDS_YAML,
            "Dockerfile.backend": render(DOCKERFILE_BACKEND_RUST, tokens),
            "Dockerfile.frontend": render(DOCKERFILE_FRONTEND, tokens),
            "frontend/package.json": render(FRONTEND_PACKAGE_JSON, tokens),
            "frontend/vite.config.js": render(FRONTEND_VITE_CONFIG, tokens),
            "frontend/index.html": render(FRONTEND_INDEX_HTML, tokens),
            "frontend/src/main.jsx": render(FRONTEND_MAIN_JSX, tokens),
            "frontend/src/App.jsx": render(FRONTEND_APP_JSX, tokens),
            "frontend/src/styles/index.css": render(FRONTEND_INDEX_CSS, tokens),
            "ssl/.gitkeep": "",
            ".gitignore": None,
        }
        files.update(rust_backend_files(tokens, warnings))
        return files
    return {
        "VERSION": "0.1.0\n",
        "CHANGELOG.md": render(CHANGELOG, tokens),
        "README.md": render(README, tokens),
        ".env.example": render(ENV_EXAMPLE, tokens),
        "docker-compose.yml": render(DOCKER_COMPOSE, tokens),
        "hub-app.yaml": render(HUB_APP_MANIFEST, tokens),
        "depends.yaml": DEPENDS_YAML,
        "Dockerfile.backend": render(DOCKERFILE_BACKEND, tokens),
        "Dockerfile.frontend": render(DOCKERFILE_FRONTEND, tokens),
        "backend/main.py": render(BACKEND_MAIN, tokens),
        "backend/models.py": render(BACKEND_MODELS, tokens),
        "backend/schemas.py": render(BACKEND_SCHEMAS, tokens),
        "backend/routes/__init__.py": BACKEND_ROUTES_INIT,
        "backend/routes/items.py": render(BACKEND_ROUTES_ITEMS, tokens),
        "backend/migrations/001_create_items.sql": render(BACKEND_MIGRATION, tokens),
        "backend/tests/__init__.py": BACKEND_TESTS_INIT,
        "backend/tests/conftest.py": render(BACKEND_CONFTEST, tokens),
        "backend/tests/test_items.py": render(BACKEND_TEST_ITEMS, tokens),
        "frontend/package.json": render(FRONTEND_PACKAGE_JSON, tokens),
        "frontend/vite.config.js": render(FRONTEND_VITE_CONFIG, tokens),
        "frontend/index.html": render(FRONTEND_INDEX_HTML, tokens),
        "frontend/src/main.jsx": render(FRONTEND_MAIN_JSX, tokens),
        "frontend/src/App.jsx": render(FRONTEND_APP_JSX, tokens),
        "frontend/src/styles/index.css": render(FRONTEND_INDEX_CSS, tokens),
        "ssl/.gitkeep": "",
        ".gitignore": None,
    }


def copy_infra(template_root: Path, target: Path, warnings: list[str],
               backend: str = "python") -> None:
    """Copie l'infra du template (READ-ONLY) — entrées optionnelles :
    absent => warning + skip. JAMAIS de backend/frontend métier du template
    (ancien pattern gras) : seuls pytest.ini (python seulement),
    docker-entrypoint.sh, public/design-system et scripts (outils
    lint-classes / verify-ui) sont repris. JAMAIS les wrappers INITIALISE.*
    ni init_new_app.*, ni les tests test_init_* du template qui importent
    INITIALISE (COPY_EXCLUDE)."""
    if not template_root.is_dir():
        warnings.append(f"template introuvable : {template_root} — infra non copiée")
        return

    infra_files = list(INFRA_FILES)
    if backend == "python":
        infra_files += INFRA_FILES_PYTHON_ONLY
    for rel in infra_files:
        src = template_root / rel
        if not src.is_file():
            warnings.append(f"fichier template absent (ignoré) : {rel}")
            continue
        dst = target / rel
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(src, dst)

    for rel in INFRA_DIRS:
        src = template_root / rel
        if not src.is_dir():
            warnings.append(f"dossier template absent (ignoré) : {rel}")
            continue
        dst = target / rel
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copytree(src, dst, dirs_exist_ok=True, ignore=COPY_EXCLUDE,
                        copy_function=shutil.copy2)

    for rel in EXEC_FILES:
        exe = target / rel
        if exe.is_file():
            try:
                exe.chmod(0o755)
            except OSError:
                pass


def copy_rust_backend(target: Path, warnings: list[str]) -> None:
    """Copie récursive rust/hub-client → backend/hub-client (contrat Hub
    embarqué, dependency path) + Cargo.lock workspace (versions de déps
    verrouillées — build reproductible ; l'entrée [[package]] du crate app
    est réconciliée par cargo au premier build)."""
    src = SOCLE_ROOT / "rust" / "hub-client"
    lock = SOCLE_ROOT / "rust" / "Cargo.lock"
    if not src.is_dir() or not lock.is_file():
        warnings.append("rust/hub-client absent — hub-client non embarqué "
                        "(backend non compilable) ; variante rust incomplète ?")
        return
    dst = target / "backend" / "hub-client"
    dst.parent.mkdir(parents=True, exist_ok=True)
    shutil.copytree(src, dst, dirs_exist_ok=True, ignore=COPY_EXCLUDE,
                    copy_function=shutil.copy2)
    shutil.copy2(lock, target / "backend" / "Cargo.lock")


def patch_makefile(target: Path, backend: str, warnings: list[str]) -> None:
    """Patch Makefile post-copy_infra (BACKEND_PATCHES[backend]) : le
    Makefile vient du template (READ-ONLY) — chaque pattern attendu absent
    → warning explicite, jamais de patch silencieux."""
    replacements = BACKEND_PATCHES.get(backend)
    if not replacements:
        return
    makefile = target / "Makefile"
    if not makefile.is_file():
        warnings.append("Makefile template absent — patch backend non appliqué")
        return
    content = makefile.read_text(encoding="utf-8")
    for old, new in replacements:
        if old not in content:
            first_line = old.strip().splitlines()[0][:70]
            warnings.append(f"pattern Makefile introuvable (patch sauté) : {first_line}")
            continue
        content = content.replace(old, new)
    makefile.write_text(content, encoding="utf-8")


# ==================================================================
# MAIN
# ==================================================================

def parse_args(argv=None):
    parser = argparse.ArgumentParser(
        prog="INITIALISE.py",
        description="Générateur d'apps fines sur socle POULIDOR (INITIALISE v2).",
    )
    parser.add_argument("--name", required=True,
                        help="Nom affiché de l'app (ex: 'Gestion Impayés')")
    parser.add_argument("--slug", required=True,
                        help="Identifiant technique (minuscules, chiffres, tirets)")
    parser.add_argument("--description", default=None,
                        help="Description courte (optionnel, défaut : le nom)")
    parser.add_argument("--backend", choices=("python", "rust"), default="python",
                        help="Type de backend : python (défaut, socle FastAPI) ou "
                             "rust (crate hub-client embarquée, miroir HUBsocle/rust/"
                             "app-skeleton — Dockerfile dataplane, Makefile patché)")
    parser.add_argument("--target", default=None,
                        help="Répertoire cible (défaut : POULIDOR/APPS/<slug>)")
    parser.add_argument("--template-root", default=None,
                        help="Racine du template infra (défaut : <parent HUBsocle>/HUBapp_TEMPLATE_base)")
    parser.add_argument("--api-port", type=int, default=None,
                        help=f"Port API (défaut : auto-détecté libre dans {API_PORT_RANGE[0]}-{API_PORT_RANGE[1]})")
    parser.add_argument("--frontend-port", type=int, default=None,
                        help=f"Port frontend (défaut : auto-détecté libre dans {FRONT_PORT_RANGE[0]}-{FRONT_PORT_RANGE[1]})")
    parser.add_argument("--subnet", default=None,
                        help="Sous-réseau Docker CIDR (défaut : premier 10.50.N.0/24 libre, sweep docker network inspect)")
    parser.add_argument("--no-symlink", action="store_true",
                        help="Ne pas créer le symlink dev 'socle' vers HUBsocle")
    parser.add_argument("--github", default=None, metavar="ORG",
                        help="Org GitHub — après génération, crée le repo distant "
                             "<org>/<slug> (privé) et pousse (gh CLI requis)")
    parser.add_argument("--adopt", action="store_true",
                        help="Cible = un clone EXISTANT du template (bouton GitHub "
                             "'Use this template') : génère en place, committe sur "
                             "l'historique existant, conserve l'origine")
    return parser.parse_args(argv)


def main(argv=None) -> None:
    args = parse_args(argv)

    if not SLUG_RE.match(args.slug):
        fail(f"slug invalide : '{args.slug}' (attendu : minuscules/chiffres/tirets, ex: mon-app)", 2)

    # Bornes du contrat hub-app.yaml (HubAppMetadata : name ≤ 100,
    # description ≤ 300) : refus explicite AVANT tout effet de bord — jamais
    # un manifeste que le Hub rejetterait (422) après génération.
    if not args.name:
        fail("--name requis : 1 à 100 caractères (contrat hub-app.yaml)", 2)
    if len(args.name) > 100:
        fail("--name : 100 caractères max (contrat hub-app.yaml)", 2)
    if len(args.description or "") > 300:
        fail("--description : 300 caractères max (contrat hub-app.yaml)", 2)

    socle_version = (SOCLE_ROOT / "VERSION").read_text(encoding="utf-8").strip()

    # --- cible ---
    if args.target:
        target = Path(args.target).expanduser().resolve()
    else:
        poulidor_root = SOCLE_ROOT.parent
        apps_root = poulidor_root / "APPS"
        base = apps_root if apps_root.is_dir() else Path.cwd()
        target = (base / args.slug).resolve()
    if args.adopt:
        if not args.target:
            fail("--adopt requiert --target (le clone GitHub 'Use this template')", 2)
        if not target.is_dir():
            fail(f"--adopt : la cible n'existe pas ou n'est pas un dossier : {target}\n"
                 f"   Clone d'abord le template (bouton 'Use this template' ou git clone), "
                 f"puis relance avec --adopt.", 2)
    else:
        if target.exists():
            fail(f"Le répertoire cible existe déjà : {target}\n"
                 f"   Choisis un autre --target ou supprime-le d'abord.")
        target.parent.mkdir(parents=True, exist_ok=True)

    # --- ressources locales (aucun réseau) ---
    # Ports déclarés par les apps existantes (APPS/*/.env) : réservés même
    # s'ils sont libres au bind socket (app arrêtée) — review Important 2.
    declared = declared_app_ports(target.parent)
    api_port = args.api_port or find_free_port(*API_PORT_RANGE, taken=declared)
    if not api_port:
        fail(f"Aucun port API libre dans {API_PORT_RANGE}", 2)
    # block=2 : le frontend réserve P ET P+1 (son futur port HTTPS).
    frontend_port = args.frontend_port or find_free_port(
        *FRONT_PORT_RANGE, block=2, taken=declared)
    if not frontend_port:
        fail(f"Aucun port frontend libre dans {FRONT_PORT_RANGE}", 2)
    subnet = args.subnet or find_free_subnet()
    socle_relpath = os.path.relpath(SOCLE_ROOT, target)
    template_root = (Path(args.template_root).expanduser().resolve()
                     if args.template_root
                     else SOCLE_ROOT.parent / "HUBapp_TEMPLATE_base")

    tokens = {
        "__NAME__": args.name,
        "__slug__": args.slug,
        "__DESCRIPTION__": args.description or args.name,
        "__API_PORT__": str(api_port),
        "__FRONTEND_PORT__": str(frontend_port),
        "__FRONTEND_HTTPS_PORT__": str(frontend_port + 1),
        "__SUBNET__": subnet,
        "__SOCLE_VERSION__": socle_version,
        "__SOCLE_RELPATH__": yaml_scalar(socle_relpath),
        "__ITEMS_MAX_NAME_LENGTH__": str(ITEMS_MAX_NAME_LENGTH_DEFAULT),
        "__DATE__": fr_date(_dt.date.today()),
        # Manifeste Hub : name/description en double quotes YAML
        # systématiques (json.dumps = sous-ensemble YAML pour les chaînes) —
        # `:` / `#` / guillemets ne peuvent pas casser le fichier. repository
        # (optionnel, cross-checké par le Hub avec l'URL du dépôt) : renseigné
        # seulement avec --github ORG, sinon commenté + marche à suivre.
        # NB : slug en clair (jamais le jeton __slug__ dans une VALEUR —
        # render() passe __slug__ avant __REPOSITORY_LINE__ : résidu).
        "__MANIFEST_NAME__": json.dumps(args.name, ensure_ascii=False),
        "__MANIFEST_DESCRIPTION__": json.dumps(args.description or args.name,
                                               ensure_ascii=False),
        "__REPOSITORY_LINE__": (
            f"repository: https://github.com/{args.github}/{args.slug}.git"
            if args.github
            else f"# repository: https://github.com/ORGANISATION/{args.slug}.git"
        ),
    }
    if args.backend == "rust":
        tokens["__HUB_CLIENT_VERSION__"] = embedded_hub_client_version()

    warnings: list[str] = []

    # --- arborescence ---
    if not args.adopt:
        target.mkdir(parents=True)
    for rel, content in build_files(tokens, args.backend, warnings).items():
        if content is None:  # .gitignore : assemblé APRÈS copy_infra
            continue
        path = target / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")

    # --- infra du template (optionnelle, warnings) ---
    copy_infra(template_root, target, warnings, args.backend)

    # --- backend rust : crate hub-client embarquée + patch Makefile ---
    if args.backend == "rust":
        copy_rust_backend(target, warnings)
    patch_makefile(target, args.backend, warnings)

    # --- .gitignore final : contenu template (copié ci-dessus par
    # copy_infra) + entrées app. L'assemblage DOIT se faire APRÈS
    # copy_infra : sinon la copie infra écrase l'append et le symlink dev
    # `socle` finit commité (review Critical 1).
    gitignore = target / ".gitignore"
    base = gitignore.read_text(encoding="utf-8") if gitignore.is_file() else ""
    gitignore.write_text(base + gitignore_append(args.backend), encoding="utf-8")

    # --- .dockerignore final : même discipline, APRÈS copy_infra. Contexte
    # de build = racine de l'app pour les deux backends : les artefacts
    # Cargo locaux (backend/target/) ne doivent pas partir au daemon.
    dockerignore = target / ".dockerignore"
    base = dockerignore.read_text(encoding="utf-8") if dockerignore.is_file() else ""
    dockerignore.write_text(base + dockerignore_append(args.backend), encoding="utf-8")

    # --- symlink dev socle (chemin CALCULÉ, jamais deviné) ---
    if not args.no_symlink:
        try:
            os.symlink(socle_relpath, target / "socle")
        except OSError as e:
            warnings.append(f"symlink socle non créé ({e}) — "
                            f"crée-le à la main : ln -s {socle_relpath} socle")

    # --- git : init (nouveau repo) ou commit en place (--adopt) + commit 0.1.0 ---
    def git(*gargs: str) -> subprocess.CompletedProcess:
        return subprocess.run(["git", "-C", str(target), *gargs],
                              capture_output=True, text=True)

    if not args.adopt:
        init = git("init", "-b", "main")
        if init.returncode != 0:
            git("init")
            git("symbolic-ref", "HEAD", "refs/heads/main")
    git("add", "-A")
    commit = subprocess.run(
        ["git", "-C", str(target), *git_identity_args(), "commit",
         "-m", render(GIT_COMMIT_MSG, tokens)],
        capture_output=True, text=True,
    )
    if commit.returncode != 0:
        warnings.append(f"commit git échoué : {commit.stderr.strip()}")

    # --- repo GitHub distant (--github ORG) : gh repo create + push ---
    if args.github:
        gh = subprocess.run(
            ["gh", "repo", "create", f"{args.github}/{args.slug}",
             "--private", "--source", str(target), "--remote", "origin", "--push"],
            capture_output=True, text=True)
        if gh.returncode != 0:
            warnings.append(f"gh repo create échoué (repo distant non créé) : "
                            f"{(gh.stderr or gh.stdout).strip()[:200]}\n"
                            f"   Crée-le à la main puis : git -C {target} remote add origin "
                            f"git@github.com:{args.github}/{args.slug}.git && "
                            f"git -C {target} push -u origin main")

    # --- rapport ---
    for w in warnings:
        print(f"⚠️  {w}", file=sys.stderr)

    symlink_note = (f"(symlink 'socle' non créé — --no-symlink ; à la main : "
                    f"ln -s {socle_relpath} socle)"
                    if args.no_symlink else f"socle dev : {socle_relpath}")
    if args.backend == "rust":
        tests_note = ("Tests backend : cargo test (référence : HUBsocle/rust/"
                      "app-skeleton, miroir canari)")
        backend_note = f"backend    : Rust (hub-client embarqué {tokens['__HUB_CLIENT_VERSION__']})"
    else:
        tests_note = "Tests backend : cd backend && python3 -m pytest -q"
        backend_note = "backend    : python (socle FastAPI)"
    print(f"""
✅ App fine générée : {args.name} ({args.slug})
   cible      : {target}
   socle      : {socle_version}  ({symlink_note})
   {backend_note}
   api        : http://localhost:{api_port}   (port {api_port})
   frontend   : http://localhost:{frontend_port} (port {frontend_port}, https {frontend_port + 1})
   subnet     : {subnet}
   git        : branche main, commit 0.1.0

NEXT STEPS :
  cd {target}
  make sync-env && make up        # .env créé depuis .env.example, ports/subnet, build, démarrage
  make health                     # GET /api/health
  # Hub : l'app s'auto-enregistre au boot (approval_status pending) puis :
  #   POST /api/apps/{args.slug}/approve  {{"approve": true}}   → rétablissement M2M automatique
  #   POST /api/users/1/apps  {{"assignments": [{{"app_id": <id>, "role": "admin"}}]}}
  # hub-app.yaml : certificat Hub (catalogue « Apps GitHub ») — renseigner
  #   metadata.repository après création du dépôt GitHub, puis pousser sur main.
  # depends.yaml : déclarer les apps appelées (poussé au Hub à l'enregistrement).
  # {tests_note}
""")


if __name__ == "__main__":
    main()
