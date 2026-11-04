#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""Synchronise les versions depuis VERSION (source de vérité).

Met à jour :
  - backend/hub_socle/__version.py  (ligne `__version__ = "..."`)
  - frontend/package.json           (ligne `"version": "..."`)

Usage :
  python3 scripts/sync_version.py           # réécrit les fichiers
  python3 scripts/sync_version.py --check   # vérifie sans écrire (exit 1 si écart)
"""
import re
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
VERSION_FILE = REPO_ROOT / "VERSION"
PY_VERSION_FILE = REPO_ROOT / "backend" / "hub_socle" / "__version.py"
PKG_JSON_FILE = REPO_ROOT / "frontend" / "package.json"


def read_version() -> str:
    if not VERSION_FILE.exists():
        print(f"ERREUR : {VERSION_FILE} introuvable", file=sys.stderr)
        sys.exit(1)
    version = VERSION_FILE.read_text(encoding="utf-8").strip()
    if not version:
        print(f"ERREUR : {VERSION_FILE} vide", file=sys.stderr)
        sys.exit(1)
    return version


def sync_py(version: str) -> tuple[bool, str]:
    """Retourne (à_modifier?, contenu attendu)."""
    if not PY_VERSION_FILE.exists():
        print(f"ERREUR : {PY_VERSION_FILE} introuvable", file=sys.stderr)
        sys.exit(1)
    content = PY_VERSION_FILE.read_text(encoding="utf-8")
    new_content, n = re.subn(
        r'^__version__\s*=\s*"[^"]*"$',
        f'__version__ = "{version}"',
        content,
        count=1,
        flags=re.MULTILINE,
    )
    if n != 1:
        print(f"ERREUR : ligne __version__ non trouvée dans {PY_VERSION_FILE}", file=sys.stderr)
        sys.exit(1)
    return new_content != content, new_content


def sync_pkg_json(version: str) -> tuple[bool, str]:
    if not PKG_JSON_FILE.exists():
        print(f"ERREUR : {PKG_JSON_FILE} introuvable", file=sys.stderr)
        sys.exit(1)
    content = PKG_JSON_FILE.read_text(encoding="utf-8")
    new_content, n = re.subn(
        r'^(\s*)"version":\s*"[^"]*",?$',
        rf'\1"version": "{version}",',
        content,
        count=1,
        flags=re.MULTILINE,
    )
    if n != 1:
        print(f'ERREUR : ligne "version" non trouvée dans {PKG_JSON_FILE}', file=sys.stderr)
        sys.exit(1)
    return new_content != content, new_content


def main() -> None:
    check = "--check" in sys.argv[1:]
    version = read_version()
    py_dirty, py_new = sync_py(version)
    pkg_dirty, pkg_new = sync_pkg_json(version)

    targets = []
    if py_dirty:
        targets.append(f"backend/hub_socle/__version.py -> {version}")
    if pkg_dirty:
        targets.append(f"frontend/package.json -> {version}")

    if not py_dirty and not pkg_dirty:
        print(f"OK : versions cohérentes ({version})")
        return

    if check:
        print("ERREUR : versions désynchronisées avec VERSION "
              f"({version}) — lancez scripts/sync_version.py :")
        for t in targets:
            print(f"  - {t}", file=sys.stderr)
        sys.exit(1)

    PY_VERSION_FILE.write_text(py_new, encoding="utf-8")
    PKG_JSON_FILE.write_text(pkg_new, encoding="utf-8")
    for t in targets:
        print(f"Synchronisé : {t}")


if __name__ == "__main__":
    main()
