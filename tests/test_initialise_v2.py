"""Tests du générateur INITIALISE v2 (génération en tmp, template fixture)."""
import subprocess
import sys
from pathlib import Path

import pytest

SOCLE_ROOT = Path(__file__).resolve().parents[1]


@pytest.fixture
def template_root(tmp_path):
    """Arbre template minimal : les fichiers que le générateur copie."""
    t = tmp_path / "template"
    for rel in ["Makefile", "scripts/update_env.py", "ACTIONS/PYTHON/INITIALISE.py",
                "hub_mcp/__init__.py", ".opencode/skills/verify-feature/SKILL.md",
                "docs/HUB_MCP.md", ".github/instructions/x.instructions.md",
                ".dockerignore", ".gitignore", "opencode.json", "INITIALISE.py",
                "nginx.conf", "nginx-ssl.conf", "MAJ.sh", "backend/entrypoint.sh",
                "backend/pytest.ini"]:
        f = t / rel
        f.parent.mkdir(parents=True, exist_ok=True)
        f.write_text("# template stub\n")
    return t


def generate(tmp_path, template_root, slug="testgen", **extra):
    target = tmp_path / "APPS" / slug
    cmd = [sys.executable, str(SOCLE_ROOT / "INITIALISE.py"),
           "--name", "Test Gen", "--slug", slug, "--description", "desc",
           "--target", str(target), "--template-root", str(template_root),
           "--api-port", "46990", "--frontend-port", "46991",
           "--subnet", "10.50.90.0/24", "--no-symlink"] + \
          [f"--{k}={v}" for k, v in extra.items()]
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
