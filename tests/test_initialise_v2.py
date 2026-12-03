# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""Tests du générateur INITIALISE v2 (génération en tmp, template fixture)."""
import importlib.util
import json
import shutil
import socket
import subprocess
import sys
from pathlib import Path

import pytest
import yaml

SOCLE_ROOT = Path(__file__).resolve().parents[1]


def _load_initialise():
    """Charge INITIALISE.py comme module (aucun effet de bord à l'import)."""
    spec = importlib.util.spec_from_file_location(
        "INITIALISE", SOCLE_ROOT / "INITIALISE.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


INITIALISE = _load_initialise()


# Fichiers du VRAI template (HUBapp_TEMPLATE_base) que le générateur copie
# légitimement. La fixture les porte TOUS : une entrée d'infra listée par
# INITIALISE.py mais absente du vrai template (fantôme) se traduit par un
# warning « template absent (ignoré) » à chaque génération.
TEMPLATE_INFRA = [
    "Makefile", "scripts/update_env.py", "hub_mcp/__init__.py",
    ".opencode/skills/verify-feature/SKILL.md", "docs/HUB_MCP.md",
    ".github/instructions/x.instructions.md", ".dockerignore", ".gitignore",
    "opencode.json", "nginx.conf", "nginx-ssl.conf", "security-headers.conf",
    "backend/pytest.ini", "frontend/docker-entrypoint.sh",
    "frontend/public/design-system/current/index.css",
    "docker-compose.https.yml", "frontend/scripts/lint-classes.mjs",
]
# Contenu MARQUÉ des fichiers lus par les cibles make copiées telles quelles
# (`up` charge docker-compose.https.yml dès que HTTPS_ENABLED != false ;
# `lint-classes` fait `cd frontend && npm run lint:classes`) : prouve que la
# copie est verbatim.
HTTPS_COMPOSE_MARKER = "# template https compose\nservices:\n  frontend: {}\n"
LINT_CLASSES_MARKER = "// template lint-classes\nprocess.exit(0)\n"
# Tests du VRAI template qui importent le module INITIALISE (que le v2 ne
# copie pas) : orphelins dans une app v2 — recopiés, ils cassent la collecte
# de tout `pytest` lancé à la racine de l'app (ModuleNotFoundError: INITIALISE).
TESTS_ORPHELINS = [
    "ACTIONS/PYTHON/tests/test_init_auto.py",      # from INITIALISE import …
    "ACTIONS/PYTHON/tests/test_init_actions.py",   # import INITIALISE
]
ORPHELIN_MARKER = "from INITIALISE import main  # test orphelin du template\n"
# Pièges du VRAI template qui ne doivent JAMAIS atteindre une app v2 :
# wrappers INITIALISE.* (relancer le INITIALISE du template sur une app v2
# la re-transforme en pattern « gras »), init_new_app.*, tests orphelins.
TEMPLATE_PIEGES = [
    "INITIALISE.py", "INITIALISE.sh", "INITIALISE.bat",
    "ACTIONS/PYTHON/INITIALISE.py", "ACTIONS/LINUX/INITIALISE.sh",
    "scripts/init_new_app.sh",
] + TESTS_ORPHELINS
# Fantômes : listés par l'ancien INFRA_FILES/EXEC_FILES, absents du vrai
# template (warnings à chaque génération).
FANTOMES = ["MAJ.sh", "backend/entrypoint.sh"]
# Le vrai template du parc : dérivé de la position du générateur (défaut de
# --template-root : <parent HUBsocle>/HUBapp_TEMPLATE_base). Dans un worktree
# (<HUBsocle>/.worktrees/_agents/<branche>) le parent immédiat n'est pas
# POULIDOR : on remonte (4 niveaux max) jusqu'au dossier qui le contient.
# None s'il est absent de la machine (les tests qui s'y appuient se skipperont).
VRAI_TEMPLATE = next(
    (parent / "HUBapp_TEMPLATE_base"
     for parent in SOCLE_ROOT.parents[:4]
     if (parent / "HUBapp_TEMPLATE_base").is_dir()),
    None,
)


def _stub(root: Path, rels: list[str]) -> None:
    for rel in rels:
        f = root / rel
        f.parent.mkdir(parents=True, exist_ok=True)
        f.write_text("# template stub\n")


@pytest.fixture
def template_root(tmp_path):
    """Arbre template minimal, fidèle au vrai template : les fichiers que le
    générateur copie (TEMPLATE_INFRA) + les pièges qu'il doit laisser sur
    place (TEMPLATE_PIEGES). Le .gitignore du template a un contenu
    DISTINCTIF pour prouver que le .gitignore final est assemblé (contenu
    template + entrées app)."""
    t = tmp_path / "template"
    _stub(t, TEMPLATE_INFRA + TEMPLATE_PIEGES)
    # Contenu MARQUÉ : les tests orphelins reproduisent le bug réel (ils
    # importent le module INITIALISE que le v2 ne copie pas).
    for rel in TESTS_ORPHELINS:
        (t / rel).write_text(ORPHELIN_MARKER)
    (t / ".gitignore").write_text("# template gitignore\n*.pyc\n")
    for rel, marker in [("docker-compose.https.yml", HTTPS_COMPOSE_MARKER),
                        ("frontend/scripts/lint-classes.mjs", LINT_CLASSES_MARKER)]:
        (t / rel).write_text(marker)
    return t


def generate(tmp_path, template_root, slug="testgen", symlink=False,
             backend=None, name="Test Gen", description="desc",
             target_override=None, **extra):
    target = tmp_path / "APPS" / slug
    cmd = [sys.executable, str(SOCLE_ROOT / "INITIALISE.py"),
           "--name", name, "--slug", slug, "--description", description,
           "--target", str(target_override or target), "--template-root", str(template_root),
           "--api-port", "46990", "--frontend-port", "46991",
           "--subnet", "10.50.90.0/24"]
    if backend:
        cmd += ["--backend", backend]
    cmd += [f"--{k}" if v is True else f"--{k}={v}"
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
    # app-b déclare FRONTEND_PORT sans HTTPS (vide) : P ET P+1 sont réservés
    # (le compose bindera frontend+1) — un voisin « frontend seul » protège
    # quand même sa paire.
    assert pris == {46910, 46960, 46961, 46970, 46971}
    # Le pair front+HTTPS déclaré de app-a (46960/46961) est skipper :
    # premier front retenu = 46962 (46962 et 46963 libres, non déclarés).
    assert INITIALISE.find_free_port(46960, 46975, block=2, taken=pris) == 46962


def test_plages_ports_dans_le_pool_hub():
    """Les plages de détection du v2 doivent être dans le pool d'allocation du Hub
    (config.py : API 9000-9499, frontend 4200-4699 par pas de 2) — sinon make sync-env
    reçoit 409 (ports hors pool) et l'app ne peut pas démarrer (labo 03/12/2026)."""
    assert INITIALISE.API_PORT_RANGE == (9000, 9499)
    assert INITIALISE.FRONT_PORT_RANGE == (4200, 4699)
    api = INITIALISE.find_free_port(*INITIALISE.API_PORT_RANGE, taken=set())
    front = INITIALISE.find_free_port(*INITIALISE.FRONT_PORT_RANGE, block=2, taken=set())
    assert 9000 <= api <= 9499 and 4200 <= front <= 4698


def test_sweep_frontend_toujours_pair_et_dans_le_pool():
    """Le Hub n'accepte qu'un port frontend PAIR (allocation par pas de 2 depuis
    4200, frontend+1 = HTTPS ≤ 4699 — port_allocator.py : souhait impair ⇒
    PortAllocationConflict = 409). Le sweep doit donc avancer au pas de 2 :
    port par port, avec 4400 seul bindé localement il renvoyait 4401 (impair)
    → 409 au make sync-env (revue round 3)."""
    end = INITIALISE.FRONT_PORT_RANGE[1]
    taken = set(range(INITIALISE.FRONT_PORT_RANGE[0], 4400))
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as blocker:
        blocker.bind(("127.0.0.1", 4400))
        blocker.listen(1)
        choisi = INITIALISE.find_free_port(*INITIALISE.FRONT_PORT_RANGE, block=2,
                                           taken=taken)
    assert choisi is not None
    assert choisi % 2 == 0, f"port frontend impair ({choisi}) : refusé par le Hub (409)"
    assert choisi <= end - 1, "frontend+1 (HTTPS) doit rester ≤ la borne du pool"
    assert choisi not in (4400, 4401)
    # Borne basse impaire (appel direct) : le premier candidat est rendu pair.
    # Plage 476xx : déjà réservée aux tests de sweep (4201 est bindé sur un
    # parc réel — l'appel find_free_port(4201, …) n'y distinguerait rien).
    depuis_impair = INITIALISE.find_free_port(47601, 47610, block=2)
    assert depuis_impair is not None and depuis_impair % 2 == 0, depuis_impair


def test_declared_app_ports_lit_aussi_env_example(tmp_path):
    """Les ports déclarés sont lus dans APPS/*/.env ET APPS/*/.env.example :
    une app v2 fraîche ne porte que .env.example (le .env naît au make
    sync-env) — deux apps générées d'affilée recevaient les mêmes ports → 409
    pour la seconde. Un FRONTEND_PORT déclaré sans HTTPS réserve aussi P+1
    (le compose bindera frontend+1) ; une app lit ses deux fichiers si
    présents, l'union est dédupliquée."""
    apps = tmp_path / "APPS"
    (apps / "a").mkdir(parents=True)
    (apps / "a" / ".env").write_text("API_PORT=9001\n")
    (apps / "b").mkdir()
    (apps / "b" / ".env.example").write_text("API_PORT=9002\nFRONTEND_PORT=4202\n")
    (apps / "c").mkdir()
    (apps / "c" / ".env").write_text("API_PORT=9003\nFRONTEND_PORT=4204\n")
    (apps / "c" / ".env.example").write_text(
        "API_PORT=9003\nFRONTEND_PORT=4204\nFRONTEND_HTTPS_PORT=4205\n")
    pris = INITIALISE.declared_app_ports(apps)
    assert pris == {9001, 9002, 4202, 4203, 9003, 4204, 4205}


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


# ==================================================================
# Manifestes Hub — hub-app.yaml (schéma hub.poulidor/v1) + depends.yaml
# générés à la racine pour les DEUX backends
# ==================================================================

def _uncommented(text: str) -> list[str]:
    return [line for line in text.splitlines()
            if line.strip() and not line.strip().startswith("#")]


@pytest.mark.parametrize("backend", [None, "rust"])
def test_manifests_generes_et_conformes_contrat_hub(tmp_path, template_root, backend):
    """Toute app v2 (python OU rust) naît avec un `hub-app.yaml` conforme au
    schéma Hub (catalogue « Apps GitHub » / ajout par l'UI — sinon 422) et un
    `depends.yaml` documenté à la racine (aucune dépendance par défaut)."""
    tag = backend or "python"
    target = tmp_path / f"gen_{tag}"
    r, _ = generate(tmp_path, template_root, backend=backend,
                    target_override=target)
    assert r.returncode == 0, r.stderr

    manifest_text = (target / "hub-app.yaml").read_text(encoding="utf-8")
    manifest = yaml.safe_load(manifest_text)
    assert manifest["apiVersion"] == "hub.poulidor/v1"
    assert manifest["kind"] == "HubApp"
    assert manifest["metadata"]["name"] == "Test Gen"
    assert manifest["metadata"]["slug"] == "testgen"
    assert manifest["metadata"]["description"] == "desc"
    assert manifest["spec"]["type"] == "business"
    assert manifest["spec"]["healthCheck"].startswith("/")
    # Sans --github : repository (optionnel, cross-checké par le Hub avec
    # l'URL du dépôt) reste commenté — jamais une URL inventée.
    assert "repository" not in manifest["metadata"]
    assert not [line for line in _uncommented(manifest_text)
                if line.strip().startswith("repository:")], manifest_text

    depends_text = (target / "depends.yaml").read_text(encoding="utf-8")
    assert "Dépendances inter-apps de cette application" in depends_text
    assert yaml.safe_load(depends_text) == {"depends_on": []}


def test_github_flag_renseigne_repository(tmp_path, template_root, monkeypatch):
    """--github ORG : le repo distant <org>/<slug> est créé —
    metadata.repository est alors renseigné ET décommenté."""
    import os
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    (bin_dir / "gh").write_text('#!/bin/sh\nexit 0\n')
    (bin_dir / "gh").chmod(0o755)
    monkeypatch.setenv("PATH", f"{bin_dir}:{os.environ['PATH']}")

    org = "POULIDOR-Audit-Developpement"
    r, target = generate(tmp_path, template_root, slug="gh-manifest", github=org)
    assert r.returncode == 0, r.stderr
    manifest_text = (target / "hub-app.yaml").read_text(encoding="utf-8")
    expected = f"repository: https://github.com/{org}/gh-manifest.git"
    uncommented = [line.strip() for line in _uncommented(manifest_text)]
    assert expected in uncommented, manifest_text
    assert yaml.safe_load(manifest_text)["metadata"]["repository"] == \
        f"https://github.com/{org}/gh-manifest.git"


def test_nom_avec_caracteres_yaml_reste_valide(tmp_path, template_root):
    """`:` / `#` / guillemets dans le nom ou la description (Review Focus 5) :
    quoting systématique — le manifeste reste du YAML valide et rend
    EXACTEMENT les chaînes (jamais un YAML cassé ni une valeur tronquée)."""
    name = 'A: "B" #1'
    description = "x: y"
    r, target = generate(tmp_path, template_root, name=name, description=description)
    assert r.returncode == 0, r.stderr
    manifest = yaml.safe_load((target / "hub-app.yaml").read_text(encoding="utf-8"))
    assert manifest["metadata"]["name"] == name
    assert manifest["metadata"]["description"] == description


def test_name_trop_long_refuse(tmp_path, template_root):
    """Contrat Hub (HubAppMetadata.name max_length=100) : refus explicite,
    jamais un hub-app.yaml que le Hub rejetterait."""
    r, _ = generate(tmp_path, template_root, name="N" * 101)
    assert r.returncode != 0
    assert "100 caractères max" in r.stderr
    assert not (tmp_path / "APPS" / "testgen").exists()


def test_name_vide_refuse(tmp_path, template_root):
    """Contrat Hub (HubAppMetadata.name min_length=1) : `--name ""` est refusé
    avant tout effet de bord — pas de cible, donc aucun dépôt git créé."""
    r, target = generate(tmp_path, template_root, name="")
    assert r.returncode != 0
    assert "--name" in r.stderr
    assert not target.exists(), "la cible ne doit pas être créée (aucun commit)"


def test_description_trop_longue_refuse(tmp_path, template_root):
    """Contrat Hub (HubAppMetadata.description max_length=300)."""
    r, _ = generate(tmp_path, template_root, description="D" * 301)
    assert r.returncode != 0
    assert "300 caractères max" in r.stderr
    assert not (tmp_path / "APPS" / "testgen").exists()


# ==================================================================
# Sortie propre — ni wrappers INITIALISE (piège : relancer le script du
# template sur une app v2), ni fantômes, ni restes Python en rust
# ==================================================================

@pytest.mark.parametrize("backend", [None, "rust"])
def test_sortie_sans_wrappers_initialise_ni_fantomes(tmp_path, template_root, backend):
    """Le template PORTE les pièges (wrappers INITIALISE.*, init_new_app.*,
    tests orphelins test_init_* qui importent INITIALISE, fantômes MAJ.sh /
    entrypoint.sh) : aucun ne doit atteindre la cible.
    backend/pytest.ini : python seulement — pas de reste Python dans un
    backend Rust."""
    tag = backend or "python"
    _stub(template_root, FANTOMES)
    target = tmp_path / f"gen_{tag}"
    r, _ = generate(tmp_path, template_root, backend=backend,
                    target_override=target)
    assert r.returncode == 0, r.stderr
    present = [rel for rel in TEMPLATE_PIEGES + FANTOMES
               if (target / rel).exists()]
    assert present == [], f"wrappers/fantômes recopiés dans la cible : {present}"
    assert (target / "backend/pytest.ini").exists() == (backend is None)


@pytest.mark.parametrize("backend", [None, "rust"])
def test_aucun_test_orphelin_import_initialise(tmp_path, backend):
    """Sur le VRAI template du parc (skip s'il est absent de la machine) :
    plus aucun fichier .py de l'app générée n'importe le module INITIALISE,
    que le v2 ne copie pas. Les tests du template qui l'importent
    (ACTIONS/PYTHON/tests/test_init_*.py) étaient recopiés et commités en
    0.1.0 : tout `pytest` lancé à la racine de l'app s'interrompait à la
    collecte (ModuleNotFoundError: INITIALISE)."""
    if VRAI_TEMPLATE is None:
        pytest.skip(f"vrai template absent (aucun HUBapp_TEMPLATE_base sibling "
                    f"de HUBsocle ou de ses parents) : {SOCLE_ROOT}")
    target = tmp_path / f"gen_{backend or 'python'}"
    r, _ = generate(tmp_path, VRAI_TEMPLATE, backend=backend,
                    target_override=target)
    assert r.returncode == 0, r.stderr
    orphelins = []
    for path in sorted(target.rglob("*.py")):
        if ".git" in path.relative_to(target).parts:
            continue
        text = path.read_text(encoding="utf-8", errors="replace")
        if "import INITIALISE" in text or "from INITIALISE" in text:
            orphelins.append(str(path.relative_to(target)))
    assert orphelins == [], \
        f"fichiers important le module INITIALISE (non copié) : {orphelins}"


@pytest.mark.parametrize("backend", [None, "rust"])
def test_aucun_warning_parasite(tmp_path, template_root, backend):
    """Plus aucun « template absent (ignoré) » à la génération : chaque
    entrée d'infra listée existe dans le vrai template (MAJ.sh et
    backend/entrypoint.sh étaient des fantômes ; backend/pytest.ini n'est
    demandé qu'en python)."""
    r, _ = generate(tmp_path, template_root, backend=backend,
                    target_override=tmp_path / f"gen_{backend or 'python'}")
    assert r.returncode == 0, r.stderr
    assert "template absent (ignoré)" not in r.stderr, r.stderr


def test_next_steps_mentionnent_make(tmp_path, template_root):
    """NEXT STEPS = le cycle make réel du template (sync-env crée le .env
    depuis .env.example + alloue ports/subnet ; up build et démarre) ; l'ancienne
    séquence manuelle npm / printf / docker compose doit avoir DISPARU
    (la 2e assertion vérifie son absence)."""
    r, _ = generate(tmp_path, template_root)
    assert r.returncode == 0, r.stderr
    assert "make sync-env && make up" in r.stdout
    assert "docker compose config && docker compose build" not in r.stdout


# ==================================================================
# Infra lue par les cibles make copiées — `up` (HTTPS) et `lint-classes`
# opérationnels dans une app v2 (les deux backends)
# ==================================================================

@pytest.mark.parametrize("backend", [None, "rust"])
def test_https_compose_et_frontend_scripts_copies(tmp_path, template_root, backend):
    """Le Makefile copié lance `docker compose -f docker-compose.yml -f
    docker-compose.https.yml up -d` dès que HTTPS_ENABLED != false (cible
    `up`) et `cd frontend && npm run lint:classes` (cible `lint-classes`,
    classes HUBCSS « fantômes »). Ni le fichier ni frontend/scripts/ n'étaient
    copiés, et le package.json généré n'avait pas de script lint:classes :
    les deux cibles cassaient dans une app v2. Copie verbatim (contenu
    marqué) + script npm pointant sur scripts/lint-classes.mjs, chemin
    relatif à frontend/ (d'où npm l'exécute)."""
    tag = backend or "python"
    target = tmp_path / f"gen_{tag}"
    r, _ = generate(tmp_path, template_root, backend=backend,
                    target_override=target)
    assert r.returncode == 0, r.stderr
    for rel, marker in [("docker-compose.https.yml", HTTPS_COMPOSE_MARKER),
                        ("frontend/scripts/lint-classes.mjs", LINT_CLASSES_MARKER)]:
        assert (target / rel).is_file(), f"non copié dans la cible : {rel}"
        assert (target / rel).read_text() == marker, rel
    scripts = json.loads((target / "frontend/package.json").read_text())["scripts"]
    assert "lint:classes" in scripts, \
        f"package.json sans script lint:classes (make lint-classes → Missing script) : {sorted(scripts)}"
    assert scripts["lint:classes"] == "node scripts/lint-classes.mjs"


def test_lint_classes_fonctionne_sur_app_generee(tmp_path):
    """Sur le VRAI template du parc (skip s'il est absent de la machine) :
    le lint des classes HUBCSS « fantômes » copié dans l'app générée tourne
    et passe (exit 0) — même appel que la cible `make lint-classes` du
    Makefile copié (`cd frontend && npm run lint:classes` → node
    scripts/lint-classes.mjs, exécuté depuis frontend/). Prouve aussi que
    HUBCSS s'applique : chaque classe JSX du shell généré (hub-shell,
    hub-container, loading) existe dans le build."""
    if VRAI_TEMPLATE is None:
        pytest.skip(f"vrai template absent (aucun HUBapp_TEMPLATE_base sibling "
                    f"de HUBsocle ou de ses parents) : {SOCLE_ROOT}")
    if shutil.which("node") is None:
        pytest.skip("node absent du PATH — lint-classes.mjs non exécutable")
    target = tmp_path / "gen_lint"
    r, _ = generate(tmp_path, VRAI_TEMPLATE, target_override=target)
    assert r.returncode == 0, r.stderr
    p = subprocess.run(["node", "scripts/lint-classes.mjs"],
                       cwd=target / "frontend", capture_output=True, text=True)
    assert p.returncode == 0, \
        f"lint-classes en échec (exit {p.returncode}) :\n{p.stdout}{p.stderr}"
