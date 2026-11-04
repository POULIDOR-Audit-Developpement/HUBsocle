# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""Tests du générateur INITIALISE v2 (génération en tmp, template fixture)."""
import importlib.util
import socket
import subprocess
import sys
from pathlib import Path

import pytest

SOCLE_ROOT = Path(__file__).resolve().parents[1]


def _load_initialise():
    """Charge INITIALISE.py comme module (aucun effet de bord à l'import)."""
    spec = importlib.util.spec_from_file_location(
        "INITIALISE", SOCLE_ROOT / "INITIALISE.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


INITIALISE = _load_initialise()


@pytest.fixture
def template_root(tmp_path):
    """Arbre template minimal : les fichiers que le générateur copie.
    Le .gitignore du template a un contenu DISTINCTIF pour prouver que le
    .gitignore final est assemblé (contenu template + entrées app)."""
    t = tmp_path / "template"
    for rel in ["Makefile", "scripts/update_env.py", "ACTIONS/PYTHON/INITIALISE.py",
                "hub_mcp/__init__.py", ".opencode/skills/verify-feature/SKILL.md",
                "docs/HUB_MCP.md", ".github/instructions/x.instructions.md",
                ".dockerignore", ".gitignore", "opencode.json", "INITIALISE.py",
                "nginx.conf", "nginx-ssl.conf", "MAJ.sh", "backend/entrypoint.sh",
                "backend/pytest.ini"]:
        f = t / rel
        f.parent.mkdir(parents=True, exist_ok=True)
        f.write_text("# template gitignore\n*.pyc\n" if rel == ".gitignore"
                     else "# template stub\n")
    return t


def generate(tmp_path, template_root, slug="testgen", symlink=False,
             target_override=None, **extra):
    target = tmp_path / "APPS" / slug
    cmd = [sys.executable, str(SOCLE_ROOT / "INITIALISE.py"),
           "--name", "Test Gen", "--slug", slug, "--description", "desc",
           "--target", str(target_override or target), "--template-root", str(template_root),
           "--api-port", "46990", "--frontend-port", "46991",
           "--subnet", "10.50.90.0/24"] + \
          [f"--{k}" if v is True else f"--{k}={v}"
           for k, v in extra.items() if v is not False]
    if not symlink:
        cmd.append("--no-symlink")
    r = subprocess.run(cmd, capture_output=True, text=True, cwd=tmp_path)
    return r, target


def test_generation_complete(tmp_path, template_root):
    r, target = generate(tmp_path, template_root)
    assert r.returncode == 0, r.stderr
    for rel in ["backend/main.py", "backend/routes/items.py", "backend/models.py",
                "backend/migrations/001_create_items.sql", "backend/tests/conftest.py",
                "frontend/package.json", "frontend/src/main.jsx", "docker-compose.yml",
                "Dockerfile.backend", "Dockerfile.frontend", ".env.example", "VERSION"]:
        assert (target / rel).exists(), rel
    assert "testgen" in (target / "docker-compose.yml").read_text()
    assert "register_settings_extra" in (target / "backend/main.py").read_text()
    assert "file:../socle/frontend" in (target / "frontend/package.json").read_text()


def test_git_commit_0_1_0(tmp_path, template_root):
    r, target = generate(tmp_path, template_root)
    log = subprocess.run(["git", "-C", str(target), "log", "--oneline"], capture_output=True, text=True).stdout
    assert "0.1.0" in log


def test_refuse_target_existant(tmp_path, template_root):
    target = tmp_path / "APPS" / "testgen"
    target.mkdir(parents=True)
    r, _ = generate(tmp_path, template_root)
    assert r.returncode != 0 and "existe" in (r.stderr + r.stdout).lower()


# ==================================================================
# Review Critical 1 — symlink `socle` jamais commité, .gitignore assemblé
# ==================================================================

def test_symlink_socle_jamais_commite_et_gitignore_assemble(tmp_path, template_root):
    """Génération par défaut (SANS --no-symlink) : le symlink dev `socle`
    n'est JAMAIS tracké par git, et le .gitignore final = contenu du
    template + ligne `socle`. L'assemblage doit se faire APRÈS copy_infra —
    sinon la copie infra écrase l'append et le symlink finit commité."""
    # Cible factice du symlink : arbre socle minimal pour que le lien soit
    # résoluble dans le sandbox (le relpath réel pointe vers HUBsocle).
    (tmp_path / "HUBsocle" / "frontend").mkdir(parents=True)
    r, target = generate(tmp_path, template_root, symlink=True)
    assert r.returncode == 0, r.stderr
    assert (target / "socle").is_symlink()
    tracked = subprocess.run(
        ["git", "-C", str(target), "ls-files"],
        capture_output=True, text=True).stdout.split()
    assert "socle" not in tracked, \
        "le symlink dev `socle` ne doit jamais être commité"
    gitignore = (target / ".gitignore").read_text()
    assert "socle" in gitignore.split(), \
        "le .gitignore final doit ignorer le symlink dev `socle`"
    assert "# template gitignore" in gitignore, \
        "le .gitignore final doit reprendre le contenu du template"


# ==================================================================
# Review Important 2 — sweep ports : réserver front+1 (HTTPS) + déclarations
# ==================================================================

def test_sweep_front_reserve_port_https_p_plus_1():
    """Si P est libre mais P+1 occupé (port HTTPS d'une autre app, bindé plus
    tard), le sweep frontend ne doit PAS retenir P : il réserve P ET P+1."""
    p0 = INITIALISE.find_free_port(47600, 47650, block=2)
    assert p0 is not None
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as blocker:
        blocker.bind(("127.0.0.1", p0 + 1))
        blocker.listen(1)
        choisi = INITIALISE.find_free_port(47600, 47650, block=2)
    assert choisi is not None
    assert choisi != p0, \
        "P retenu alors que P+1 (port HTTPS) est occupé"


def test_sweep_exclut_ports_declarations_env_apps(tmp_path):
    """Les ports déclarés dans les .env d'apps existantes (APPS/*/.env) sont
    exclus du sweep : une app arrêtée ne bind pas ses ports (libres au
    sweep socket) mais les a réservés."""
    apps = tmp_path / "APPS"
    (apps / "app-a").mkdir(parents=True)
    (apps / "app-a" / ".env").write_text(
        "APP_SLUG=app-a\nAPI_PORT=46910\nFRONTEND_PORT=46960\n"
        "FRONTEND_HTTPS_PORT=46961\n")
    (apps / "app-b").mkdir(parents=True)
    (apps / "app-b" / ".env").write_text(
        "FRONTEND_PORT=46970\nFRONTEND_HTTPS_PORT=\n")
    pris = INITIALISE.declared_app_ports(apps)
    assert pris == {46910, 46960, 46961, 46970}
    # Le pair front+HTTPS déclaré de app-a (46960/46961) est skipper :
    # premier front retenu = 46962 (46962 et 46963 libres, non déclarés).
    assert INITIALISE.find_free_port(46960, 46975, block=2, taken=pris) == 46962


# ==================================================================
# --github <org> : création du repo distant + push (gh CLI)
# ==================================================================

def test_github_flag_cree_et_pousse(tmp_path, template_root, monkeypatch):
    """--github <org> : après génération, `gh repo create <org>/<slug>`
    --private --source <target> --remote origin --push est exécuté."""
    import os
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    gh_log = tmp_path / "gh.log"
    (bin_dir / "gh").write_text(f'#!/bin/sh\necho "$@" >> "{gh_log}"\nexit 0\n')
    (bin_dir / "gh").chmod(0o755)
    monkeypatch.setenv("PATH", f"{bin_dir}:{os.environ['PATH']}")

    r, target = generate(tmp_path, template_root, slug="gh-app",
                         github="POULIDOR-Audit-Developpement")
    assert r.returncode == 0, r.stderr
    log = gh_log.read_text()
    assert "repo create POULIDOR-Audit-Developpement/gh-app" in log
    assert "--private" in log
    assert "--source" in log and str(target) in log
    assert "--remote" in log and "origin" in log
    assert "--push" in log


def test_github_flag_echec_non_bloquant(tmp_path, template_root, monkeypatch):
    """gh en échec (non authentifié…) : warning, génération OK quand même."""
    import os
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    (bin_dir / "gh").write_text('#!/bin/sh\necho "gh: not authenticated" >&2\nexit 1\n')
    (bin_dir / "gh").chmod(0o755)
    monkeypatch.setenv("PATH", f"{bin_dir}:{os.environ['PATH']}")

    r, target = generate(tmp_path, template_root, slug="gh-fail",
                         github="POULIDOR-Audit-Developpement")
    assert r.returncode == 0, r.stderr
    assert (target / "backend/main.py").exists()
    combined = (r.stderr + r.stdout).lower()
    assert "gh" in combined or "github" in combined


# ==================================================================
# --adopt : cible = clone EXISTANT du template (bouton GitHub
# « Use this template ») — génération en place, historique conservé
# ==================================================================

def _init_clone(target: Path, origin_url: str) -> None:
    """Simule un clone « Use this template » : repo avec historique + origin."""
    target.mkdir(parents=True)
    (target / "backend").mkdir()
    (target / "backend" / "main.py").write_text("# ancien main du template\n")
    subprocess.run(["git", "-C", str(target), "init", "-b", "main"],
                   capture_output=True, text=True)
    subprocess.run(["git", "-C", str(target), "add", "-A"],
                   capture_output=True, text=True)
    subprocess.run(["git", "-C", str(target), "commit", "-m", "template initial"],
                   capture_output=True, text=True)
    subprocess.run(["git", "-C", str(target), "remote", "add", "origin", origin_url],
                   capture_output=True, text=True)


def test_adopt_genere_en_place_historique_conserve(tmp_path, template_root):
    target = tmp_path / "APPS" / "adopted"
    _init_clone(target, "https://github.com/org/adopted.git")
    r, _ = generate(tmp_path, template_root, slug="adopted", adopt=True)
    assert r.returncode == 0, r.stderr
    # le main.py du template est ÉCRASÉ par le généré (substitué)
    assert "create_app" in (target / "backend/main.py").read_text()
    assert "adopted" in (target / "docker-compose.yml").read_text()
    # historique conservé : commit initial + commit 0.1.0 (pas de ré-init)
    log = subprocess.run(["git", "-C", str(target), "log", "--oneline"],
                         capture_output=True, text=True).stdout
    assert "template initial" in log and "0.1.0" in log
    # l'origine du clone est conservée
    remotes = subprocess.run(["git", "-C", str(target), "remote", "-v"],
                             capture_output=True, text=True).stdout
    assert "github.com/org/adopted.git" in remotes


def test_adopt_sans_target_refuse(tmp_path, template_root):
    r, _ = generate(tmp_path, template_root, slug="adopted-x", adopt=True)
    assert r.returncode != 0
    assert "--adopt" in (r.stderr + r.stdout) or "target" in (r.stderr + r.stdout).lower()


def test_adopt_cible_inexistante_refuse(tmp_path, template_root):
    r, target = generate(tmp_path, template_root, slug="adopted-y", adopt=True,
                         target_override=str(tmp_path / "APPS" / "inexistante"))
    assert r.returncode != 0
