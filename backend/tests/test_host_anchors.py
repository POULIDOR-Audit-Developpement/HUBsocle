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
import inspect
from pathlib import Path

from hub_socle import cert_sync, hub_client
from hub_socle.config import get_app_version
from hub_socle.routes import docs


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
    src_version = inspect.getsource(get_app_version)
    assert "/app/VERSION" in src_version
    assert src_version.index("/app/VERSION") < src_version.index("Path.cwd()")

    src_depends = inspect.getsource(hub_client._find_depends_file)
    assert hub_client.DEPENDS_DOCKER_FILE == Path("/app/depends.yaml")
    assert src_depends.index("DEPENDS_DOCKER_FILE") < src_depends.index("Path.cwd()")

    src_changelog = inspect.getsource(docs.get_changelog_path)
    assert "/app/CHANGELOG.md" in src_changelog
    assert src_changelog.index("/app/CHANGELOG.md") < src_changelog.index("Path.cwd()")

    src_ssl = inspect.getsource(cert_sync._get_ssl_dir)
    assert "/app/ssl" in src_ssl
    assert src_ssl.index("/app/ssl") < src_ssl.index("Path.cwd()")
