# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""Tests de la re-synchro des certs HTTPS émis par la PKI du HUB."""
import logging
from pathlib import Path
from unittest.mock import AsyncMock, patch

import pytest

from hub_socle.cert_sync import _get_ssl_dir, _same_content, _write_if_changed, CERT_FILES

PEM_CERT = "-----BEGIN CERTIFICATE-----\nCERTPEM\n-----END CERTIFICATE-----\n"
PEM_KEY = "-----BEGIN PRIVATE KEY-----\nKEYPEM\n-----END PRIVATE KEY-----\n"
PEM_CA = "-----BEGIN CERTIFICATE-----\nCAPEM\n-----END CERTIFICATE-----\n"


def test_same_content_detects_difference(tmp_path):
    f = tmp_path / "a.pem"
    f.write_text("AAA")
    assert _same_content(tmp_path, "a.pem", "AAA") is True
    assert _same_content(tmp_path, "a.pem", "BBB") is False
    assert _same_content(tmp_path, "missing.pem", "AAA") is False


def test_write_if_changed_writes_and_reports(tmp_path):
    changed = _write_if_changed(tmp_path, "server.crt", "PEM1")
    assert changed is True and (tmp_path / "server.crt").read_text() == "PEM1"
    changed2 = _write_if_changed(tmp_path, "server.crt", "PEM1")
    assert changed2 is False


# test_ssl_dir_default_is_project_root_ssl supprimé : tautologique (il
# réaffirmait la formule du résolveur). Remplacé par les tests comportementaux
# de tests/test_host_anchors.py (ssl/ dans le CWD + recours ancre package).


def test_ssl_dir_env_override(monkeypatch):
    """En conteneur, SSL_DIR=/app/ssl (volume ./ssl:/app/ssl) doit être honoré."""
    monkeypatch.setenv("SSL_DIR", "/app/ssl")
    assert _get_ssl_dir() == Path("/app/ssl")


async def test_sync_certs_once_writes_then_noop(tmp_path, monkeypatch):
    """Intégration : 1er appel écrit les fichiers + reload, 2e appel ne fait rien."""
    import hub_socle.cert_sync as cert_sync

    cert_data = {"cert": PEM_CERT, "key": PEM_KEY, "ca": PEM_CA, "san": ["mon-app.local"]}

    monkeypatch.setattr(cert_sync, "_get_ssl_dir", lambda: tmp_path)
    monkeypatch.setattr(
        "hub_socle.hub_client.hub_client.fetch_app_cert", AsyncMock(return_value=cert_data)
    )
    reload_calls = []
    monkeypatch.setattr(cert_sync, "_reload_nginx", lambda: reload_calls.append(1))

    # 1er appel : fichiers écrits, reload déclenché
    changed = await cert_sync.sync_certs_once()
    assert changed is True
    assert (tmp_path / "server.crt").read_text() == PEM_CERT
    assert (tmp_path / "server.key").read_text() == PEM_KEY
    assert (tmp_path / "ca.crt").read_text() == PEM_CA
    assert len(reload_calls) == 1

    # 2e appel : contenu identique → pas de réécriture ni reload
    changed2 = await cert_sync.sync_certs_once()
    assert changed2 is False
    assert len(reload_calls) == 1


async def test_sync_certs_once_no_cert_returns_false(tmp_path, monkeypatch):
    """Si le HUB ne renvoie pas de cert (erreur/réseau), on ne touche à rien."""
    import hub_socle.cert_sync as cert_sync

    monkeypatch.setattr(cert_sync, "_get_ssl_dir", lambda: tmp_path)
    monkeypatch.setattr(
        "hub_socle.hub_client.hub_client.fetch_app_cert", AsyncMock(return_value=None)
    )
    reload_calls = []
    monkeypatch.setattr(cert_sync, "_reload_nginx", lambda: reload_calls.append(1))

    assert await cert_sync.sync_certs_once() is False
    assert not (tmp_path / "server.crt").exists()
    assert reload_calls == []


async def test_sync_certs_once_permission_error_explicit_log(tmp_path, monkeypatch, caplog):
    """ssl/ non inscriptible par l'UID de l'API → log explicite, pas de crash.

    Cause historique (incident) : certs générés en ROOT par l'entrypoint
    frontend dans le bind partagé (server.key root:root 0600) → PermissionError
    au read/write de cert_sync (appuser). Le diagnostic doit nommer le
    répertoire, l'UID courant et le remède — pas un traceback générique toutes
    les 6h. Pas de reload nginx, retour False (rien n'a été écrit).
    """
    import hub_socle.cert_sync as cert_sync

    cert_data = {"cert": PEM_CERT, "key": PEM_KEY, "ca": PEM_CA}

    monkeypatch.setattr(cert_sync, "_get_ssl_dir", lambda: tmp_path)
    monkeypatch.setattr(
        "hub_socle.hub_client.hub_client.fetch_app_cert", AsyncMock(return_value=cert_data)
    )

    def _deny_write(directory, filename, content):
        raise PermissionError(13, "Permission denied")

    monkeypatch.setattr(cert_sync, "_write_if_changed", _deny_write)
    reload_calls = []
    monkeypatch.setattr(cert_sync, "_reload_nginx", lambda: reload_calls.append(1))

    with caplog.at_level(logging.ERROR, logger="cert_sync"):
        changed = await cert_sync.sync_certs_once()

    assert changed is False
    assert reload_calls == []
    errors = [r.getMessage() for r in caplog.records if r.levelno >= logging.ERROR]
    assert errors, "aucun log d'erreur émis"
    joined = "\n".join(errors)
    assert "non inscriptible" in joined
    assert str(tmp_path) in joined
    assert "chown" in joined  # le remède doit être dans le message


async def test_sync_certs_once_permission_error_on_read_same_content(tmp_path, monkeypatch, caplog):
    """Même panne quand c'est la LECTURE qui échoue (server.key root 0600 :
    _same_content → read_text lève PermissionError avant tout write)."""
    import hub_socle.cert_sync as cert_sync

    cert_data = {"cert": PEM_CERT, "key": PEM_KEY, "ca": PEM_CA}

    monkeypatch.setattr(cert_sync, "_get_ssl_dir", lambda: tmp_path)
    monkeypatch.setattr(
        "hub_socle.hub_client.hub_client.fetch_app_cert", AsyncMock(return_value=cert_data)
    )

    def _deny_read(directory, filename, expected):
        raise PermissionError(13, "Permission denied")

    monkeypatch.setattr(cert_sync, "_same_content", _deny_read)
    reload_calls = []
    monkeypatch.setattr(cert_sync, "_reload_nginx", lambda: reload_calls.append(1))

    with caplog.at_level(logging.ERROR, logger="cert_sync"):
        changed = await cert_sync.sync_certs_once()

    assert changed is False
    assert reload_calls == []
    errors = [r.getMessage() for r in caplog.records if r.levelno >= logging.ERROR]
    assert any("non inscriptible" in m for m in errors)
