# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""Tests comportementaux des ancres de chemins en mode HOST (dev hors Docker).

L'extraction Task 2 a niché le socle un niveau plus bas
(``backend/x.py`` → ``backend/hub_socle/x.py``), ce qui a décalé les ancres
relatives au package d'un cran sur l'hôte (``backend/VERSION`` au lieu de
``<racine>/VERSION``). Les résolveurs doivent retomber sur ``Path.cwd()``
(racine du dépôt app ou socle) AVANT les ancres package, tandis que les
candidats Docker (``/app/...``) restent prioritaires et inchangés.

Note hôte de dev : ces tests supposent qu'aucun des fichiers /app/VERSION,
/app/depends.yaml, /app/CHANGELOG.md, /app/ssl n'existe sur la machine
(cas normal hors conteneur) — sinon les candidats Docker masqueraient le CWD,
ce qui est exactement le comportement voulu en conteneur.
"""
import ast
import inspect
from pathlib import Path

from hub_socle import cert_sync, hub_client
from hub_socle.config import get_app_version
from hub_socle.routes import docs


def _code_src(func) -> str:
    """Source du corps de func, docstring retirée.

    Les docstrings citent souvent les littéraux (``/app/VERSION``, ``/app/ssl``...)
    sans que leur position reflète l'ordre réel du code : sans ce retrait, un
    garde-fou d'ordre passerait même si l'ordre du code était inversé ou si le
    candidat Docker avait disparu.
    """
    src = inspect.getsource(func)
    first = ast.parse(src).body[0].body[0]
    if (
        isinstance(first, ast.Expr)
        and isinstance(first.value, ast.Constant)
        and isinstance(first.value.value, str)
    ):
        lines = src.splitlines(keepends=True)
        del lines[first.lineno - 1 : first.end_lineno]
        return "".join(lines)
    return src


def _assert_ordered_before(src: str, first: str, second: str, label: str) -> None:
    """Dans le code (docstring exclue), `first` doit exister et précéder `second`."""
    assert first in src, f"{label} : marqueur absent du code : {first!r}"
    assert second in src, f"{label} : marqueur absent du code : {second!r}"
    assert src.index(first) < src.index(second), (
        f"{label} : {first!r} doit apparaître avant {second!r} dans le code"
    )


def test_app_version_from_cwd(tmp_path, monkeypatch):
    """Host : VERSION à la racine du CWD (dépôt app ou socle) est lue."""
    (tmp_path / "VERSION").write_text("9.9.9-test\n")
    monkeypatch.chdir(tmp_path)
    assert get_app_version() == "9.9.9-test"


def test_depends_file_from_cwd(tmp_path, monkeypatch):
    """Host : depends.yaml à la racine du CWD est trouvé par le résolveur."""
    depends = tmp_path / "depends.yaml"
    depends.write_text("depends_on:\n  - slug: exemple-app-2\n")
    monkeypatch.chdir(tmp_path)
    assert hub_client._find_depends_file() == depends


def test_changelog_from_cwd(tmp_path, monkeypatch):
    """Host : CHANGELOG.md à la racine du CWD est trouvé par le localisateur."""
    changelog = tmp_path / "CHANGELOG.md"
    changelog.write_text("# Changelog\n\n## [1.0.0] - 2026-01-01\n")
    monkeypatch.chdir(tmp_path)
    assert docs.get_changelog_path() == changelog


def test_ssl_dir_from_cwd(tmp_path, monkeypatch):
    """Host : ssl/ à la racine du CWD est retenu sans SSL_DIR.

    Remplace le test tautologique ``test_ssl_dir_default_is_project_root_ssl``
    de test_cert_sync.py, qui réaffirmait la formule du résolveur au lieu d'un
    comportement (choix documenté dans fix-anchors-report.md).
    """
    ssl_dir = tmp_path / "ssl"
    ssl_dir.mkdir()
    monkeypatch.delenv("SSL_DIR", raising=False)
    monkeypatch.chdir(tmp_path)
    assert cert_sync._get_ssl_dir() == ssl_dir


def test_ssl_dir_falls_back_to_package_anchor_without_cwd_ssl(tmp_path, monkeypatch):
    """Sans SSL_DIR ni ssl/ dans le CWD ni /app/ssl : la dernière ancre package
    (backend/, ex-racine projet) reste le recours — ordre de priorité conservé."""
    monkeypatch.delenv("SSL_DIR", raising=False)
    monkeypatch.chdir(tmp_path)  # tmp_path sans ssl/
    expected = Path(cert_sync.__file__).resolve().parent.parent / "ssl"
    assert cert_sync._get_ssl_dir() == expected


def test_docker_candidates_still_first():
    """Invariance Docker : chaque résolveur garde son candidat /app/... et le
    place AVANT le candidat CWD (sinon un CWD hôte changerait le comportement
    en conteneur)."""
    src_version = _code_src(get_app_version)
    _assert_ordered_before(src_version, '"/app/VERSION"', "Path.cwd()", "get_app_version")

    src_depends = _code_src(hub_client._find_depends_file)
    assert hub_client.DEPENDS_DOCKER_FILE == Path("/app/depends.yaml")
    _assert_ordered_before(src_depends, "DEPENDS_DOCKER_FILE", "Path.cwd()", "_find_depends_file")

    src_changelog = _code_src(docs.get_changelog_path)
    _assert_ordered_before(src_changelog, '"/app/CHANGELOG.md"', "Path.cwd()", "get_changelog_path")

    src_ssl = _code_src(cert_sync._get_ssl_dir)
    _assert_ordered_before(src_ssl, '"/app/ssl"', "Path.cwd()", "_get_ssl_dir")
