# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""Tests INITIALISE v2 `--backend rust` (génération en tmp, template fixture).

- Non-régression : le mode python (défaut) produit un arbre IDENTIQUE à
  celui d'avant l'introduction du flag (INITIALISE.py extrait de git),
  SAUF le shell frontend volontairement aligné (cf. test_generated_front_shell) ;
- Mode rust : arbre attendu (crate backend + hub-client embarqué +
  Cargo.lock), Dockerfile dataplane, compose durci inchangé, .env.example
  BACKEND_KIND/APP_HUB_CLIENT_VERSION/APP_SOCLE_TARGET sans
  APP_SOCLE_VERSION, Makefile patché, tests backend absents du généré ;
- scripts/sync_hub_client.py : aligne le .env sur la crate embarquée.
"""
import importlib.util
import os
import re
import shutil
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

# Motifs Makefile du VRAI template (extraits verbatim de
# HUBapp_TEMPLATE_base/Makefile) — le patch BACKEND_PATCHES["rust"] les
# remplace ; la fixture reproduit ces lignes à l'identique.
MAKEFILE_FIXTURE = '''
sync-env: ## Allouer les ports via le Hub si absents, puis synchroniser FRONTEND_HTTPS_PORT et APP_VERSION
\t@if [ ! -f .env ]; then cp .env.example .env && echo "🆕 Premier démarrage : .env créé depuis .env.example — adaptez APP_SLUG, HUB_HOST et les secrets (POSTGRES_PASSWORD) si besoin."; fi
\t@python3 scripts/sync_socle_version.py || { echo "❌ Alignement socle requis — cf. message ci-dessus"; exit 1; }
\t@python3 ACTIONS/PYTHON/sync_hub_host.py --quiet

build: sync-env ## Construire les images Docker

test: ## Lancer les tests pytest sur l'hôte (SQLite en mémoire, rapide, parallèle)
\tcd backend && python3 -m pytest -n $(XDIST_WORKERS) -v

test-seq: ## Tests pytest séquentiels (debug flaky / ordre-dépendant)
\tcd backend && python3 -m pytest -v

test-docker: ensure-api-fresh ## Lancer pytest dans le conteneur api (env Docker, image runtime)
\t# --user 1000 (appuser) : le conteneur démarre en root sans DAC_OVERRIDE,
\t# /app/storage (lock d'enregistrement) appartient à appuser → PermissionError sinon.
\t$(COMPOSE) exec --user 1000 api python -m pytest -n $(XDIST_WORKERS) -v

test-docker-cov: ensure-api-fresh ## Pytest + couverture dans le conteneur api
\t$(COMPOSE) exec --user 1000 api python -m pytest -n $(XDIST_WORKERS) --cov=. --cov-report=term-missing -v

test-cov: ## Lancer les tests avec couverture (hôte)
\tcd backend && python3 -m pytest -n $(XDIST_WORKERS) --cov=. --cov-report=html -v
'''


@pytest.fixture
def template_root(tmp_path):
    """Arbre template minimal : les fichiers que le générateur copie. Le
    Makefile porte les VRAIS motifs du template (patch rust testables).
    backend/pytest.ini y figure : copié en python seulement (sa présence
    en rust est une régression)."""
    t = tmp_path / "template"
    for rel in ["scripts/update_env.py", "ACTIONS/PYTHON/INITIALISE.py",
                "hub_mcp/__init__.py", ".opencode/skills/verify-feature/SKILL.md",
                "docs/HUB_MCP.md", ".github/instructions/x.instructions.md",
                ".dockerignore", ".gitignore", "opencode.json",
                "nginx.conf", "nginx-ssl.conf", "backend/pytest.ini"]:
        f = t / rel
        f.parent.mkdir(parents=True, exist_ok=True)
        f.write_text("# template stub\n")
    (t / "Makefile").write_text(MAKEFILE_FIXTURE, encoding="utf-8")
    return t


def generate(tmp_path, template_root, slug="testgen", symlink=False,
             backend=None, target_override=None, **extra):
    target = tmp_path / "APPS" / slug
    cmd = [sys.executable, str(SOCLE_ROOT / "INITIALISE.py"),
           "--name", "Test Gen", "--slug", slug, "--description", "desc",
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
    if target_override:
        target = Path(target_override)
    return r, target


def _tree(root: Path) -> dict[str, str]:
    """Arbre plat {chemin relatif: contenu} — .git exclu (métadonnées de
    commit non comparables), symlinks représentés par leur cible."""
    out: dict[str, str] = {}
    for path in sorted(root.rglob("*")):
        rel = path.relative_to(root)
        if ".git" in rel.parts:
            continue
        if path.is_symlink():
            out[str(rel)] = f"symlink:{os.readlink(path)}"
        elif path.is_file():
            out[str(rel)] = path.read_text(encoding="utf-8", errors="replace")
    return out


def _extract_pre_patch_initialise(tmp_path) -> Path | None:
    """Extrait INITIALISE.py tel qu'AVANT l'introduction de `--backend`
    (parent du plus ancien commit touchant la chaîne), pour comparer les
    arbres générés avant/après patch. None si indéterminable (pytest.skip
    côté test — jamais de faux vert)."""
    def git(*args: str) -> subprocess.CompletedProcess:
        return subprocess.run(["git", "-C", str(SOCLE_ROOT), *args],
                              capture_output=True, text=True)

    if not (SOCLE_ROOT / ".git").exists():
        return None
    head = git("show", "HEAD:INITIALISE.py")
    if head.returncode != 0:
        return None
    if '"--backend", choices' not in head.stdout:
        # HEAD est antérieur au flag : référence directe.
        source, commit = head.stdout, "HEAD"
    else:
        log = git("log", "--format=%H", "--reverse", "-S",
                  '"--backend", choices', "--", "INITIALISE.py")
        if log.returncode != 0 or not log.stdout.strip():
            return None
        first = log.stdout.split()[0]
        parent = git("rev-parse", f"{first}^")
        if parent.returncode != 0:
            return None  # le flag est là dès le commit racine : pas d'état avant
        src = git("show", f"{parent.stdout.strip()}:INITIALISE.py")
        if src.returncode != 0:
            return None
        source, commit = src.stdout, parent.stdout.strip()
    # L'ancien script résout SOCLE_ROOT = son propre dossier : reproduire la
    # structure minimale (VERSION) pour un run équivalent.
    socle_old = tmp_path / "socle_old"
    socle_old.mkdir(exist_ok=True)
    shutil.copy2(SOCLE_ROOT / "VERSION", socle_old / "VERSION")
    old_py = socle_old / "INITIALISE.py"
    old_py.write_text(source, encoding="utf-8")
    print(f"référence pré-patch : {commit}")
    return old_py


# ==================================================================
# Non-régression — mode python : arbre identique avant/après patch
# ==================================================================

def test_python_mode_unchanged(tmp_path, template_root):
    """Le mode python (défaut) génère EXACTEMENT le même arbre qu'avant
    l'introduction du flag `--backend` (aucun changement comportemental)."""
    old_py = _extract_pre_patch_initialise(tmp_path)
    assert old_py is not None, \
        "référence pré-patch indéterminable — investiguer l'historique git"
    old_target = tmp_path / "gen_old"
    r_old = subprocess.run(
        [sys.executable, str(old_py), "--name", "Test Gen", "--slug", "treeold",
         "--description", "desc", "--target", str(old_target),
         "--template-root", str(template_root), "--api-port", "46990",
         "--frontend-port", "46991", "--subnet", "10.50.90.0/24", "--no-symlink"],
        capture_output=True, text=True, cwd=tmp_path)
    assert r_old.returncode == 0, r_old.stderr

    # MÊME slug (tous les fichiers tokenisés en dépendent), cibles distinctes.
    r_new, new_target = generate(
        tmp_path, template_root, slug="treeold", target_override=tmp_path / "gen_new")
    assert r_new.returncode == 0, r_new.stderr

    old_tree = _tree(old_target)
    new_tree = _tree(new_target)
    # __SOCLE_RELPATH__ (dev symlink du compose) dépend de l'EMPLACEMENT du
    # générateur — l'ancien script tourne depuis sa copie tmp ; ce n'est pas
    # un changement de comportement, on normalise le chemin.
    old_rel = os.path.relpath(old_py.parent, old_target)
    new_rel = os.path.relpath(SOCLE_ROOT, new_target)
    old_tree = {
        key: value.replace(old_rel, new_rel)
        for key, value in old_tree.items()
    }
    # Shell frontend volontairement mis à jour depuis le patch « UI shell »
    # (parité Header version / dark mode / Déconnexion avec
    # HUBapp_TEMPLATE_base/routes/root.jsx, import du contrat CSS socle
    # §5.7, barre header app-side recette hub-shell HUBCSS) : ces trois
    # fichiers sortent de la comparaison stricte — leur contrat NOUVEAU est
    # asserté par test_generated_front_shell. Tout autre écart entre
    # l'arbre pré-flag et l'arbre généré reste une régression.
    shell_files = {
        "frontend/src/App.jsx",
        "frontend/src/main.jsx",
        "frontend/src/styles/index.css",
    }
    old_tree = {k: v for k, v in old_tree.items() if k not in shell_files}
    new_tree = {k: v for k, v in new_tree.items() if k not in shell_files}
    assert old_tree == new_tree, \
        f"mode python modifié : {set(old_tree) ^ set(new_tree)} / " \
        f"{[k for k in old_tree if k in new_tree and old_tree[k] != new_tree[k]]}"


# ==================================================================
# Shell frontend généré — contrat UI (Header version/dark mode/Déconnexion)
# ==================================================================

def test_generated_front_shell(tmp_path, template_root):
    """Le shell frontend généré (variantes python ET rust — mêmes gabarits
    embarqués) embarque le Header socle : version, statut Hub, dark mode,
    Déconnexion + MessageArchive, import du contrat CSS socle (§5.7) et
    barre header stylée app-side (recette hub-shell HUBCSS). Parité avec
    HUBapp_TEMPLATE_base/routes/root.jsx."""
    for backend, tag in ((None, "python"), ("rust", "rust")):
        r, target = generate(tmp_path, template_root, backend=backend,
                             target_override=tmp_path / f"shell_{tag}")
        assert r.returncode == 0, r.stderr
        main_jsx = (target / "frontend/src/main.jsx").read_text()
        app_jsx = (target / "frontend/src/App.jsx").read_text()
        index_css = (target / "frontend/src/styles/index.css").read_text()
        # Contrat CSS socle : import présent et placé AVANT le CSS applicatif.
        assert "import '@poulidor/hub-socle/styles.css'" in main_jsx, backend
        assert main_jsx.index("hub-socle/styles.css") \
            < main_jsx.index("./styles/index.css"), backend
        # Header socle + thème persisté + messagerie complète.
        assert "components/Header.jsx" in app_jsx, backend
        assert '<Header theme={theme} toggleTheme={toggleTheme} />' in app_jsx, backend
        assert "localStorage.getItem('theme')" in app_jsx, backend
        assert "data-theme" in app_jsx, backend
        assert "MessageArchive" in app_jsx, backend
        # Barre header app-side (hors périmètre HUBCSS) + empilement mobile.
        assert "header {" in index_css, backend
        assert "@media (max-width: 768px)" in index_css, backend


# ==================================================================
# Mode rust — arbre attendu
# ==================================================================

def test_rust_mode_generates_expected_tree(tmp_path, template_root):
    r, target = generate(tmp_path, template_root, backend="rust")
    assert r.returncode == 0, r.stderr

    for rel in ["backend/Cargo.toml", "backend/src/main.rs", "backend/src/lib.rs",
                "backend/src/items.rs", "backend/migrations/001_create_items.sql",
                "backend/hub-client/Cargo.toml", "backend/hub-client/src/lib.rs",
                "backend/hub-client/src/config.rs", "backend/Cargo.lock",
                "backend/.dockerignore", "Dockerfile.backend", "Dockerfile.frontend",
                "docker-compose.yml", ".env.example", "VERSION", "CHANGELOG.md",
                "scripts/sync_hub_client.py", "ssl/.gitkeep", "Makefile",
                "frontend/package.json"]:
        assert (target / rel).exists(), rel

    # Dockerfile = pattern dataplane (builder rust + runtime slim + curl).
    dockerfile = (target / "Dockerfile.backend").read_text()
    assert "rust:1-slim-bookworm" in dockerfile
    assert "debian:bookworm-slim" in dockerfile
    assert "EXPOSE 8000" in dockerfile
    # Builds apt silencieux : frontend non interactif dans le Dockerfile
    # généré (l'export du script d'installation n'entre pas dans docker build).
    assert "ENV DEBIAN_FRONTEND=noninteractive" in dockerfile
    # Fix round 1 C-1/I-1 : WORKDIR /app AVANT l'écriture de VERSION
    # (sinon RUN echo > /app/VERSION sans dossier = build cassé) et cache
    # JWKS relatif « storage/hub_jwks_cache.json » résoluble sous /app.
    workdir_pos = dockerfile.index("WORKDIR /app")
    version_pos = dockerfile.index('RUN echo "${APP_VERSION}" > VERSION')
    assert workdir_pos < version_pos, "WORKDIR /app doit précéder l'écriture de VERSION"

    # Compose : api construite depuis ./backend, healthcheck /api/health,
    # durcissement inchangé.
    compose = (target / "docker-compose.yml").read_text()
    assert "context: ./backend" in compose
    assert "curl -sf http://localhost:8000/api/health" in compose
    assert "no-new-privileges:true" in compose
    assert "cap_drop:" in compose
    assert "condition: service_healthy" in compose

    # .env.example : rust + hub-client + cible socle, SANS APP_SOCLE_VERSION.
    env = (target / ".env.example").read_text()
    assert "BACKEND_KIND=rust" in env
    assert re.search(r"^APP_HUB_CLIENT_VERSION=\d+\.\d+\.\d+$", env, re.M)
    assert re.search(r"^APP_SOCLE_TARGET=\d+\.\d+\.\d+$", env, re.M)
    assert "APP_SOCLE_VERSION" not in env

    # Crate générée : package = slug, dépendance path hub-client, miroir
    # EXACT du squelette de référence (items.rs).
    cargo = (target / "backend/Cargo.toml").read_text()
    assert 'name = "testgen"' in cargo
    assert 'path = "hub-client"' in cargo
    ref_items = (SOCLE_ROOT / "rust" / "app-skeleton" / "src" / "items.rs").read_text()
    assert (target / "backend/src/items.rs").read_text() == \
        ref_items.replace("app-skeleton", "testgen")

    # Tests backend absents du généré (ils vivent dans HUBsocle/rust).
    assert not (target / "backend/tests").exists()


# ==================================================================
# Mode rust — Makefile patché
# ==================================================================

def test_rust_makefile_patched(tmp_path, template_root):
    r, target = generate(tmp_path, template_root, backend="rust")
    assert r.returncode == 0, r.stderr
    makefile = (target / "Makefile").read_text()
    # sync-env → sync_hub_client.py (remplace sync_socle_version.py).
    assert "scripts/sync_hub_client.py" in makefile
    assert "scripts/sync_socle_version.py" not in makefile
    # test/test-docker → cargo test ; check fraîcheur image supprimé.
    assert "cd backend && cargo test" in makefile
    assert "cd backend && python3 -m pytest" not in makefile
    assert "test-docker: ensure-api-fresh" not in makefile
    assert "pytest -n $(XDIST_WORKERS) -v" not in makefile
    # bump-* inchangés (VERSION source unique) : pas de mention cargo dans
    # une cible bump.
    for line in makefile.splitlines():
        if line.startswith("bump-"):
            assert "cargo" not in line, line


def test_python_makefile_untouched(tmp_path, template_root):
    """Mode python : le Makefile copié du template n'est PAS patché."""
    r, target = generate(tmp_path, template_root)
    assert r.returncode == 0, r.stderr
    makefile = (target / "Makefile").read_text()
    assert "scripts/sync_socle_version.py" in makefile
    assert "scripts/sync_hub_client.py" not in makefile
    assert "cd backend && python3 -m pytest -n $(XDIST_WORKERS) -v" in makefile


# ==================================================================
# Slug regex toujours appliqué (mode rust)
# ==================================================================

def test_slug_regex_still_enforced(tmp_path, template_root):
    r, _ = generate(tmp_path, template_root, slug="Bad_Slug", backend="rust")
    assert r.returncode != 0
    assert "slug invalide" in (r.stderr + r.stdout)


# ==================================================================
# scripts/sync_hub_client.py — alignement du .env sur la crate
# ==================================================================

def test_sync_hub_client_script_aligns_version(tmp_path, template_root):
    r, target = generate(tmp_path, template_root, backend="rust")
    assert r.returncode == 0, r.stderr
    script = target / "scripts" / "sync_hub_client.py"
    assert script.exists()

    cargo = (target / "backend" / "hub-client" / "Cargo.toml").read_text()
    crate_version = re.search(r'^version\s*=\s*"([^"]+)"', cargo, re.M).group(1)

    # Divergence .env vs crate → aligne le .env + exit 1 ACTIONNABLE.
    (target / ".env").write_text(
        "APP_SLUG=testgen\nAPP_HUB_CLIENT_VERSION=0.0.9\n", encoding="utf-8")
    p = subprocess.run([sys.executable, str(script)],
                       capture_output=True, text=True, cwd=target)
    assert p.returncode == 1, f"divergence doit échouer explicitement : {p}"
    assert crate_version in (p.stdout + p.stderr)
    assert "APP_HUB_CLIENT_VERSION=0.0.9" not in (target / ".env").read_text()
    assert f"APP_HUB_CLIENT_VERSION={crate_version}" in (target / ".env").read_text()

    # Idempotent : aligné → exit 0, aucune écriture.
    p2 = subprocess.run([sys.executable, str(script)],
                        capture_output=True, text=True, cwd=target)
    assert p2.returncode == 0, p2

    # .env absent → no-op silencieux (premier démarrage).
    (target / ".env").unlink()
    p3 = subprocess.run([sys.executable, str(script)],
                        capture_output=True, text=True, cwd=target)
    assert p3.returncode == 0, p3


# ==================================================================
# Mode rust — tokens substitués (identité de l'app)
# ==================================================================

def test_rust_tokens_substituted(tmp_path, template_root):
    r, target = generate(tmp_path, template_root, slug="mon-rust", backend="rust")
    assert r.returncode == 0, r.stderr
    leftovers = []
    for path in (target / "backend").rglob("*"):
        if path.is_file():
            content = path.read_text(encoding="utf-8", errors="replace")
            if "__NAME__" in content or "__slug__" in content:
                leftovers.append(str(path.relative_to(target)))
    for path in [target / "hub-app.yaml", target / "Dockerfile.backend",
                 target / "docker-compose.yml", target / ".env.example",
                 target / "CHANGELOG.md"]:
        content = path.read_text(encoding="utf-8")
        # Tokens d'identité + tokens du manifeste Hub (__MANIFEST_*__,
        # __REPOSITORY_LINE__) : aucun résidu dans les fichiers racine.
        for token in ("__NAME__", "__slug__", "__MANIFEST", "__REPOSITORY__"):
            assert token not in content, f"{path} : token non substitué {token}"
    assert leftovers == [], f"tokens non substitués : {leftovers}"
    assert 'mon-rust' in (target / "Dockerfile.backend").read_text()
    # Self-reference du squelette : la crate générée ne doit PLUS référencer
    # `app_skeleton` (identifiant) ni `app-skeleton` (nom) — le main.rs
    # copié doit importer la crate RENOMMÉE, sinon la génération ne
    # compile pas (bug réel payé une fois : cargo check de l'app générée).
    for path in (target / "backend").rglob("*"):
        if path.is_file() and path.suffix in {".rs", ".toml"}:
            content = path.read_text(encoding="utf-8", errors="replace")
            assert "app_skeleton" not in content, path
            assert "app-skeleton" not in content, path
    main_rs = (target / "backend/src/main.rs").read_text()
    assert "use mon_rust::items::items_router" in main_rs, \
        "main.rs doit importer la crate générée (snake_case du slug)"
