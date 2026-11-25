# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""T2 (migration app-exemple → socle) — deps métier embarquées + peerDeps React 19.

Offline-first : aucune app fine ne peut `pip install` au build — les deps
métier des apps migrées doivent vivre dans les `dependencies` runtime du
socle (sinon `make test-docker` et le boot cassent dans l'image).

peerDeps front : les apps existantes migrées tournent React 19 + lucide
récent (app-exemple : react 19.2, lucide-react 0.562) — les bornes `^18.2.0`
refusent l'install (npm ERESOLVE).
"""

import json
import tomllib
from pathlib import Path

import pytest

SOCLE_ROOT = Path(__file__).resolve().parents[2]

# Deps métier portées par la migration app-exemple (requirements.txt du fork,
# absentes du socle 2.32.0).
REQUIRED_RUNTIME_DEPS = [
    "sqlmodel",
    "pandas",
    "openpyxl",
    "xlrd",
    "typer",
    "passlib",
    "bcrypt",
    # Rendu Word des apps fines (exemple-app : document_generator.py,
    # `from docx import Document`) — vague B8.
    "python-docx",
    # Export XLS 97-2003 d'une app fine (mon-app) — vague 5.
    "xlwt",
    # Polygones GeoJSON (exemple-app, backend/matching/) — vague 6.
    "shapely",
]


def _declared_deps() -> list[str]:
    data = tomllib.loads((SOCLE_ROOT / "backend" / "pyproject.toml").read_text())
    return [d for d in data["project"]["dependencies"]]


def _norm(requirement: str) -> str:
    """'passlib[bcrypt]>=1.7.4,<2.0' → 'passlib'."""
    head = requirement.split(";")[0].strip()
    for sep in ("[", ">", "<", "=", "!", " "):
        head = head.split(sep)[0]
    return head.lower()


@pytest.mark.parametrize("pkg", REQUIRED_RUNTIME_DEPS)
def test_runtime_dep_declared(pkg):
    deps = _declared_deps()
    names = {_norm(d) for d in deps}
    assert pkg in names, (
        f"'{pkg}' absent des dependencies runtime du socle — "
        f"une app fine qui l'importe ne build pas (offline-first)"
    )


def test_frontend_peer_deps_accept_react19_and_recent_lucide():
    pkg = json.loads((SOCLE_ROOT / "frontend" / "package.json").read_text())
    peers = pkg["peerDependencies"]
    # Borne basse large (>=) : accepte 18.x ET 19.x — un caret ^18.2.0
    # rejette React 19 (ERESOLVE au npm install de l'app migrée).
    assert peers["react"].startswith(">="), peers["react"]
    assert peers["react-dom"].startswith(">="), peers["react-dom"]
    assert peers["lucide-react"].startswith(">="), peers["lucide-react"]
