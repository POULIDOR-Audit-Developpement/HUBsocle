# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""Tests INITIALISE v2 `--backend rust` (génération en tmp, template fixture).

- Mode python (défaut) : contrat des fichiers clés de l'arbre généré
  (test_python_tree_cles — remplace la comparaison stricte à l'historique
  git, cassée par conception dès que la sortie python évolue) ;
- Mode rust : arbre attendu (crate backend + hub-client embarqué +
  Cargo.lock), Dockerfile dataplane, compose durci inchangé (contexte de
  build = racine de l'app, parité template), .env.example
  BACKEND_KIND/APP_HUB_CLIENT_VERSION/APP_SOCLE_TARGET sans
  APP_SOCLE_VERSION, Makefile patché, tests backend absents du généré ;
- Image : `COPY depends.yaml /app/depends.yaml` dans les DEUX Dockerfiles ;
- scripts/sync_hub_client.py : aligne le .env sur la crate embarquée.
"""
import importlib.util
import re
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


# ==================================================================
# Mode python (défaut) — contrat des fichiers clés de l'arbre généré
# ==================================================================

def test_python_tree_cles(tmp_path, template_root):
    """Le mode python (défaut) produit l'arbre attendu : manifestes Hub à la
    racine (hub-app.yaml + depends.yaml), backend Python (main.py +
    pytest.ini, JAMAIS de crate Cargo), Dockerfile.backend à la racine de
    l'app, et un .dockerignore racine sans entrée Cargo (backend/target/ est
    un artefact du backend Rust uniquement)."""
    r, target = generate(tmp_path, template_root)
    assert r.returncode == 0, r.stderr

    for rel in ["hub-app.yaml", "depends.yaml", "backend/main.py",
                "backend/pytest.ini", "Dockerfile.backend", "docker-compose.yml",
                "Makefile", ".dockerignore"]:
        assert (target / rel).exists(), rel
    assert not (target / "backend/Cargo.toml").exists()
    dockerignore = (target / ".dockerignore").read_text()
    assert "backend/target/" not in dockerignore, dockerignore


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


def test_front_shell_hubcss(tmp_path, template_root):
    """Zone authentifiée de la coquille générée (python ET rust — mêmes
    gabarits embarqués) conforme à la recette canonique HUBCSS (HOW2USE
    § Canonical Recipe : hub-container > PageHeader > un seul hub-toolbar >
    hub-panel hub-panel--padded), en classes du design system uniquement.

    Constat labo (app générée, utilisateur connecté) : le Header socle était
    stylé, mais <h1>, <input>, <button>, <ul> et <p role="alert"> nus
    rendaient une zone authentifiée sans panneau ni bouton — le build HUBCSS
    remet les éléments à zéro (font-size inherit, fond transparent, pas de
    bordure). `make lint-classes` restait vert : il prouve seulement que les
    classes existent, pas que la page est composée.

    Contrat : aucun style en ligne ; classes de la recette et atomes du DS ;
    règles 1 (pas de retour : page racine) et 2 (un seul hub-toolbar, premier
    enfant du panneau) ; titre de page en <span> portant hub-page-header-title
    — le Header socle rend déjà le <h1> de l'app (Header.jsx) : jamais de
    second h1 ; tableau enveloppé d'un défilement horizontal (classe
    réellement livrée dans le build : overflow-x-auto, cf. exemple
    minimal-react du DS — hub-table-scroll n'existe pas) ; plus aucun
    contrôle ni liste nus. L'existence de chaque classe dans le build est
    prouvée par test_lint_classes_fonctionne_sur_app_generee (v2)."""
    for backend, tag in ((None, "python"), ("rust", "rust")):
        r, target = generate(tmp_path, template_root, backend=backend,
                             target_override=tmp_path / f"hubcss_{tag}")
        assert r.returncode == 0, r.stderr
        app_jsx = (target / "frontend/src/App.jsx").read_text()

        # Aucun style en ligne nulle part dans la coquille (texte brut).
        assert "style={{" not in app_jsx, f"{backend} : style en ligne résiduel"

        # Markup réel : les commentaires JSX ({/* … */}) ne produisent aucun
        # nœud — retirés avant les assertions de structure.
        markup = re.sub(r"\{/\*.*?\*/\}", "", app_jsx, flags=re.S)

        # Classes de la recette + atomes du design system (jetons des
        # attributs className), combinaisons sur un même élément.
        class_attrs = re.findall(r'className="([^"]*)"', markup)
        used = {tok for attr in class_attrs for tok in attr.split()}
        for cls in ("hub-page-header", "hub-page-header-title", "hub-page-header-meta",
                    "hub-panel", "hub-panel--padded", "hub-toolbar", "hub-input",
                    "hub-button", "hub-button-secondary", "hub-button--sm",
                    "hub-alert", "hub-alert-danger", "hub-skeleton", "hub-empty-state",
                    "hub-table", "hub-table--bordered", "overflow-x-auto"):
            assert cls in used, f"{backend} : classe absente {cls}"
        for combo in ("hub-panel hub-panel--padded", "hub-alert hub-alert-danger",
                      "hub-button hub-button-secondary hub-button--sm"):
            assert any(combo in attr for attr in class_attrs), f"{backend} : {combo}"

        # Règle 1 — page racine : pas de retour ; jamais de second <h1>
        # (celui de l'app vient du Header socle) ni de titre nu.
        assert "<h1" not in markup, backend
        assert "hub-page-header-back" not in markup, backend
        assert '<span className="hub-page-header-title">Test Gen</span>' in markup, backend

        # Règle 2 — un seul hub-toolbar, premier enfant du panneau de contenu.
        assert len(re.findall(r'className="[^"]*\bhub-toolbar\b', markup)) == 1, backend
        assert re.search(
            r'<section className="hub-panel hub-panel--padded[^"]*">\s*'
            r'<form className="hub-toolbar"', markup), backend

        # Tableau : défilement horizontal autorisé par une classe du build ;
        # colonne « Nom » en w-full (utilitaire livré) pour que la colonne
        # action se réduise à son contenu — sinon le layout auto répartit la
        # largeur entre les deux colonnes et les boutons flottent au milieu.
        assert re.search(
            r'<div className="overflow-x-auto[^"]*">\s*'
            r'<table className="hub-table hub-table--bordered">', markup), backend
        assert '<th scope="col" className="w-full">Nom</th>' in markup, backend

        # Chargement : structure du DS (SkeletonText) — conteneur
        # hub-skeleton-text, lignes hub-skeleton, écart par utilitaire.
        assert re.search(
            r'<div className="hub-skeleton-text[^"]*"[^>]*role="status"[^>]*>\s*'
            r'(?:<div className="hub-skeleton" aria-hidden="true" />\s*)+</div>', markup), \
            f"{backend} : squelette de chargement hors structure SkeletonText"

        # Erreur = alerte du DS (pas un <p role="alert"> nu).
        assert re.search(r'<div className="hub-alert hub-alert-danger[^"]*" role="alert">', markup), backend

        # Plus aucun contrôle ni liste nus.
        for tag_open in _open_control_tags(markup):
            assert 'className="hub-' in tag_open, \
                f"{backend} : contrôle sans classe du design system : {tag_open}"
        assert len(_open_control_tags(markup)) == 3, backend  # input, Ajouter, Supprimer
        for bare in ("<ul", "<li", 'role="alert">{error}</p>', "Chargement...</p>"):
            assert bare not in markup, f"{backend} : markup nu résiduel {bare!r}"


def _open_control_tags(markup: str) -> list[str]:
    """Balises ouvrantes <button …> / <input …> d'un source JSX. La fin de
    balise est le premier « > » qui n'est pas celui d'une flèche de fonction
    (onClick={() => …}) ni d'un opérateur (>=) : une regex `[^>]*>` tronquerait
    la balise au `=>` du onClick, et une regex à lookahead négatif l'omettrait
    silencieusement — dans les deux cas le contrôle « pas de bouton nu »
    passerait à côté du bouton Supprimer."""
    tags = []
    for m in re.finditer(r"<(?:button|input)\b", markup):
        end = m.end()
        while markup[end] != ">" or markup[end - 1] == "=":
            end += 1
        tags.append(markup[m.start():end + 1])
    return tags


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
                "hub-app.yaml", "depends.yaml",
                "Dockerfile.backend", "Dockerfile.frontend",
                "docker-compose.yml", ".env.example", "VERSION", "CHANGELOG.md",
                "scripts/sync_hub_client.py", "ssl/.gitkeep", "Makefile",
                "frontend/package.json"]:
        assert (target / rel).exists(), rel
    # Contexte de build = racine : plus de backend/.dockerignore (mort).
    assert not (target / "backend/.dockerignore").exists()
    assert not (target / "backend/pytest.ini").exists()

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

    # Compose : contexte de build = RACINE de l'app (parité template —
    # depends.yaml, à la racine, voyage dans l'image), Dockerfile.backend
    # à la racine ; healthcheck /api/health et durcissement inchangés. Seul
    # le bloc api est regardé : le frontend a aussi `context: .`.
    compose = (target / "docker-compose.yml").read_text()
    api_block = compose.split("# === API BACKEND", 1)[1].split("# === FRONTEND", 1)[0]
    assert re.search(r"^\s+context: \.\s*$", api_block, re.M), api_block
    assert re.search(r"^\s+dockerfile: Dockerfile\.backend\s*$", api_block, re.M), api_block
    assert "curl -sf http://localhost:8000/api/health" in compose
    assert "no-new-privileges:true" in compose
    assert "cap_drop:" in compose
    assert "condition: service_healthy" in compose

    # .dockerignore RACINE (contexte de build) : exclut les artefacts Cargo
    # locaux de l'app (backend/target/ — sinon `cargo test` local envoie des
    # Go au daemon).
    dockerignore = (target / ".dockerignore").read_text()
    assert "backend/target/" in dockerignore.splitlines(), dockerignore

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
# Image — depends.yaml embarqué + contexte de build = racine (les 2 backends)
# ==================================================================

@pytest.mark.parametrize("backend", [None, "rust"])
def test_dockerfiles_incluent_depends_yaml(tmp_path, template_root, backend):
    """`COPY depends.yaml /app/depends.yaml` dans Dockerfile.backend des
    DEUX backends : le socle (backend/ puis racine /app) et la crate
    hub-client (CWD /app) le lisent au register pour pousser les
    dépendances inter-apps au Hub."""
    r, target = generate(tmp_path, template_root, backend=backend,
                         target_override=tmp_path / f"gen_{backend or 'python'}")
    assert r.returncode == 0, r.stderr
    dockerfile = (target / "Dockerfile.backend").read_text()
    assert "COPY depends.yaml /app/depends.yaml" in dockerfile, dockerfile


def test_rust_dockerfile_copies_prefixees_backend(tmp_path, template_root):
    """Contexte de build Rust = racine de l'app : toute source COPY du
    contexte part de backend/ (sauf --from= et depends.yaml, à la racine).
    Une COPY non préfixée cherche ses sources à la racine → build cassé."""
    r, target = generate(tmp_path, template_root, backend="rust")
    assert r.returncode == 0, r.stderr
    dockerfile = (target / "Dockerfile.backend").read_text()
    copies = [line for line in dockerfile.splitlines()
              if line.startswith("COPY ") and "--from=" not in line
              and "depends.yaml" not in line]
    assert len(copies) == 6, copies
    for line in copies:
        assert line.startswith("COPY backend/"), \
            f"source hors backend/ (contexte = racine) : {line}"


def test_dockerignore_rust_append_isole_par_saut_de_ligne(tmp_path, template_root):
    """L'append .dockerignore (rust) commence par un saut de ligne : collé à
    un .dockerignore de template SANS newline final, il fusionnerait avec la
    dernière règle (ex. `ssl/` → `ssl/# Artefacts…` : règle perdue)."""
    (template_root / ".dockerignore").write_text("# dernière règle du template")
    r, target = generate(tmp_path, template_root, backend="rust")
    assert r.returncode == 0, r.stderr
    lines = (target / ".dockerignore").read_text().splitlines()
    assert "# dernière règle du template" in lines, lines
    assert "backend/target/" in lines, lines
    assert any(l.startswith("# Artefacts Cargo locaux") for l in lines), lines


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
