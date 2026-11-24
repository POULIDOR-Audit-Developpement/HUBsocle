# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""
Parité multi-instances hub_client ↔ crate Rust hub-client (Tasks 1-4 du plan
« course d'identité M2M au boot multi-instances ») :

1. Écritures atomiques (tmp `<cible>.tmp.<pid>` même répertoire, 0600 posé à
   la création, os.replace) du fichier credentials et du cache JWKS persistant
   — un lecteur concurrent (autre instance sur le volume partagé) ne lit
   jamais un fichier tronqué/moitié-écrit ;
2. Surcharge env HUB_CLIENT_STORAGE_DIR du dossier storage de base (défaut
   /app/storage inchangé) ;
3. Resync sous flock avec ADOPTION du fichier partagé sans appel réseau
   (anti-ré-émission croisée) ;
4. Register idempotent : header X-Hub-Register-Idempotent: 1 sur CHAQUE POST
   register + branche réponse `secret_rotated: false` (TOP-LEVEL) → garder
   les credentials mémoire sans save ni recover (contrat Hub Task 6).

Hub simulé via mock httpx (jamais de Hub réel) ; storage injecté dans
tmp_path ; aucune attente réseau.
"""
import asyncio
import os
import fcntl
import threading
from datetime import datetime, timedelta, timezone
from pathlib import Path
from unittest.mock import AsyncMock, MagicMock

import pytest

import hub_socle.auth as auth_module
from hub_socle import hub_client as hc
from hub_socle.config import APP_VERSION
from hub_socle.hub_client import HubClient, HubCredentials

# NB : asyncio_mode=auto (pytest.ini) — les tests async n'ont pas besoin de
# marqueur ; le test sync (constante cooldown) reste sync.

# Contrat Hub réel (HUB_base Task 6) : `secret_rotated` est une clé TOP-LEVEL
# du JSON de réponse, JAMAIS dans `credentials`.


def _idempotent_response(client_id="sa-mon-app"):
    """Chemin idempotent : preuve M2M valide → secret conservé, réponse sans
    client_secret, `secret_rotated` TOP-LEVEL False."""
    response = MagicMock()
    response.status_code = 200
    response.json.return_value = {
        "message": "register idempotent — secret conservé",
        "application": {"slug": "mon-app"},
        "credentials": {"client_id": client_id},
        "is_new": False,
        "pending_approval": False,
        "secret_rotated": False,
    }
    return response


def _rotated_response(client_id="cid-rotated", client_secret="sec-rotated"):
    """Chemin rotation (T1, force-replace, Hub sans token valide…) :
    credentials fraîches, `secret_rotated` TOP-LEVEL True."""
    response = MagicMock()
    response.status_code = 200
    response.json.return_value = {
        "message": "app reconnectée — secret régénéré",
        "application": {"slug": "mon-app"},
        "credentials": {"client_id": client_id, "client_secret": client_secret},
        "is_new": False,
        "pending_approval": False,
        "secret_rotated": True,
    }
    return response


def _legacy_full_response(client_id, client_secret, is_new=False):
    """Vieux Hub : 200 avec client_id + client_secret, sans la clé
    `secret_rotated` (absence = comportement actuel inchangé)."""
    response = MagicMock()
    response.status_code = 200
    response.json.return_value = {
        "is_new": is_new,
        "credentials": {"client_id": client_id, "client_secret": client_secret},
    }
    return response


def _token_response():
    response = MagicMock()
    response.status_code = 200
    response.json.return_value = {"access_token": "tok_abc123"}
    return response


def _fail_response(status=500):
    response = MagicMock()
    response.status_code = status
    response.text = "boom"
    return response


def _register_call(mock_http):
    """Retourne l'appel POST fait vers /api/apps/register (pattern des tests
    hub_client existants)."""
    for call in mock_http.post.await_args_list:
        url = call.args[0] if call.args else call.kwargs.get("url", "")
        if url.endswith("/api/apps/register"):
            return call
    return None


def _regenerate_calls(mock_http):
    return [
        call
        for call in mock_http.post.await_args_list
        if (call.args[0] if call.args else call.kwargs.get("url", "")).endswith(
            "/api/apps/me/regenerate-secret"
        )
    ]


def _redirect_storage(monkeypatch, tmp_path):
    """Isolation storage : credentials + lock fichier dans tmp_path."""
    monkeypatch.setattr(hc, "CREDENTIALS_FILE", str(tmp_path / ".hub_credentials"))
    monkeypatch.setattr(hc, "REGISTER_LOCK_FILE", str(tmp_path / ".hub_register.lock"))


def _write_credentials_file(path, content):
    with open(path, "w") as f:
        f.write(content)


def _inode(path):
    return os.stat(path).st_ino


# ---------------------------------------------------------------------------
# 1. Écritures atomiques — credentials + cache JWKS
# ---------------------------------------------------------------------------


class TestSaveCredentialsAtomic:
    async def test_save_credentials_atomic_0600(self, tmp_path, monkeypatch):
        """Fichier credentials : contenu 3 lignes, mode 0600, AUCUN résidu
        `<cible>.tmp.<pid>` après la sauvegarde (parité Rust Task 1)."""
        _redirect_storage(monkeypatch, tmp_path)
        hub = HubClient()
        hub._credentials = HubCredentials(
            client_id="cid", client_secret="sec", version="0.6.0"
        )

        hub._save_credentials_to_file()

        path = tmp_path / ".hub_credentials"
        assert path.read_text() == "cid\nsec\n0.6.0"
        mode = os.stat(path).st_mode & 0o777
        assert mode == 0o600, f"credentials en mode 0600, obtenu {oct(mode)}"
        leftovers = [p.name for p in tmp_path.iterdir() if ".tmp." in p.name]
        assert leftovers == [], f"pas de résidu tmp : {leftovers}"

    async def test_save_credentials_replaces_file_atomically(
        self, tmp_path, monkeypatch
    ):
        """La réécriture REMPLACE l'entrée (os.replace → nouvelle inode) au
        lieu de tronquer le fichier en place — sinon un lecteur concurrent
        (autre instance) lirait un contenu déchiré (parité sonde inode Rust)."""
        _redirect_storage(monkeypatch, tmp_path)
        path = tmp_path / ".hub_credentials"
        _write_credentials_file(path, "old-cid\nold-sec\n1.2.2")
        inode_before = _inode(path)

        hub = HubClient()
        hub._credentials = HubCredentials(
            client_id="cid-2", client_secret="sec-2", version=APP_VERSION
        )
        hub._save_credentials_to_file()

        assert path.read_text() == f"cid-2\nsec-2\n{APP_VERSION}"
        assert _inode(path) != inode_before, (
            "remplacement atomique attendu (tmp + os.replace) — le fichier ne "
            "doit jamais être tronqué en place"
        )


class TestAuthPersistentCacheAtomic:
    async def test_save_key_to_persistent_cache_is_atomic(self, tmp_path, monkeypatch):
        """Cache JWKS persistant : tmp + os.replace (permissions inchangées) —
        jamais de troncature en place lisible déchirée par une autre instance
        (parité Rust Task 1, save_persistent_cache)."""
        cache_path = tmp_path / "hub_jwks_cache.json"
        cache_path.write_text('{"keys": [], "stale": true}')
        inode_before = _inode(cache_path)
        monkeypatch.setattr(auth_module, "JWKS_PERSISTENT_CACHE_PATH", cache_path)

        auth = auth_module.HubAuth()
        assert auth._save_key_to_persistent_cache([{"kid": "kid-a"}]) is True

        assert cache_path.exists()
        assert _inode(cache_path) != inode_before, (
            "remplacement atomique attendu (tmp + os.replace)"
        )
        leftovers = [p.name for p in tmp_path.iterdir() if ".tmp." in p.name]
        assert leftovers == [], f"pas de résidu tmp : {leftovers}"


# ---------------------------------------------------------------------------
# 2. Surcharge env HUB_CLIENT_STORAGE_DIR
# ---------------------------------------------------------------------------


class TestResolveStorageBase:
    def test_env_set_overrides_default(self, monkeypatch):
        """Env défini et non vide → surcharge (parité resolve_storage_base Rust)."""
        monkeypatch.setenv("HUB_CLIENT_STORAGE_DIR", "/tmp/hub-test-x")
        assert hc._resolve_storage_base().as_posix() == "/tmp/hub-test-x"

    def test_env_unset_falls_back_to_default(self, monkeypatch):
        """Env absent → défaut conteneur /app/storage inchangé."""
        monkeypatch.delenv("HUB_CLIENT_STORAGE_DIR", raising=False)
        assert hc._resolve_storage_base().as_posix() == "/app/storage"

    def test_env_empty_falls_back_to_default(self, monkeypatch):
        """Env vide → défaut (parité `or` Python : unset OU vide)."""
        monkeypatch.setenv("HUB_CLIENT_STORAGE_DIR", "")
        assert hc._resolve_storage_base().as_posix() == "/app/storage"


# ---------------------------------------------------------------------------
# 3. Resync sous flock : adoption du fichier partagé sans réseau
# ---------------------------------------------------------------------------


class TestRecoverAdoption:
    async def test_recover_adopts_fresher_shared_credentials(
        self, tmp_path, monkeypatch
    ):
        """Nos credentials A en mémoire, puis une autre instance a resync avant
        nous (fichier réécrit avec B) → recover_credentials ADOPTE B sans
        AUCUN appel réseau (le re-register ré-émettrait un secret et
        invaliderait l'autre instance)."""
        _redirect_storage(monkeypatch, tmp_path)
        creds_path = tmp_path / ".hub_credentials"
        _write_credentials_file(
            creds_path, f"cid-a\nsec-a\n{APP_VERSION}"
        )

        hub = HubClient()
        hub._credentials = HubCredentials(client_id="cid-a", client_secret="sec-a")

        # L'autre instance a réécrit le fichier partagé (credentials B).
        _write_credentials_file(creds_path, f"cid-b\nsec-b\n{APP_VERSION}")

        mock_http = MagicMock()
        mock_http.post = AsyncMock(return_value=_fail_response())
        hub._get_client = AsyncMock(return_value=mock_http)

        ok = await hub._recover_credentials()

        assert ok is True
        assert hub._credentials.client_id == "cid-b", "credentials B adoptées"
        assert hub._credentials.client_secret == "sec-b"
        assert hub._credentials.version == APP_VERSION, "version du fichier"
        assert (
            mock_http.post.await_count == 0
        ), f"AUCUN appel réseau lors d'une adoption ({mock_http.post.await_args_list})"
        # Fichier intact (adoption sans réécriture).
        assert creds_path.read_text() == f"cid-b\nsec-b\n{APP_VERSION}"

    async def test_recover_rotates_when_file_unchanged(self, tmp_path, monkeypatch):
        """Fichier = mémoire = A (secret périmé partout) → chaîne actuelle :
        re-register → credentials mises à jour depuis la réponse."""
        _redirect_storage(monkeypatch, tmp_path)
        creds_path = tmp_path / ".hub_credentials"
        _write_credentials_file(creds_path, f"cid-a\nsec-a\n{APP_VERSION}")

        hub = HubClient()
        hub._credentials = HubCredentials(client_id="cid-a", client_secret="sec-a")

        mock_http = MagicMock()
        mock_http.post = AsyncMock(
            side_effect=[_token_response(), _rotated_response()]
        )
        hub._get_client = AsyncMock(return_value=mock_http)

        ok = await hub._recover_credentials()

        assert ok is True
        assert hub._credentials.client_id == "cid-rotated"
        assert hub._credentials.client_secret == "sec-rotated"
        assert mock_http.post.await_count == 2  # mint + register
        register_calls = [
            c for c in mock_http.post.await_args_list if _register_call_eligible(c)
        ]
        assert len(register_calls) == 1, "exactement 1 POST register"
        assert creds_path.read_text() == (
            f"cid-rotated\nsec-rotated\n{APP_VERSION}"
        ), "credentials mises à jour dans le fichier"

    async def test_recover_idempotent_keeps_credentials(self, tmp_path, monkeypatch):
        """Le POST register du self-heal porte aussi le marqueur : register →
        409 → re-register trusted → `secret_rotated: false` → credentials
        mémoire conservées, aucun save, aucun fallback regenerate-secret.
        (Le 409 est géré par _do_register côté Python, comme dans la crate
        Rust où do_register délègue à recover_credentials.)"""
        _redirect_storage(monkeypatch, tmp_path)
        creds_path = tmp_path / ".hub_credentials"
        _write_credentials_file(creds_path, "old-cid\nold-sec\n1.2.2")

        hub = HubClient()
        hub._credentials = HubCredentials(
            client_id="old-cid", client_secret="old-sec"
        )

        mock_http = MagicMock()
        mock_http.post = AsyncMock(
            side_effect=[_token_response(), _fail_response(409), _idempotent_response()]
        )
        hub._get_client = AsyncMock(return_value=mock_http)

        ok = await hub._do_register()

        assert ok is True
        assert hub._credentials.client_id == "old-cid", "mémoire conservée"
        assert hub._credentials.client_secret == "old-sec"
        assert creds_path.read_text() == "old-cid\nold-sec\n1.2.2", "fichier intact"
        register_calls = [
            c for c in mock_http.post.await_args_list if _register_call_eligible(c)
        ]
        assert len(register_calls) == 2, "register initial (409) + trusted, rien de plus"
        assert _regenerate_calls(mock_http) == [], "aucun fallback legacy"
        # Le register trusted porte le marqueur idempotent.
        trusted_headers = register_calls[-1].kwargs.get("headers")
        assert trusted_headers.get("X-Hub-Register-Idempotent") == "1"


def _register_call_eligible(call):
    url = call.args[0] if call.args else call.kwargs.get("url", "")
    return url.endswith("/api/apps/register")


# ---------------------------------------------------------------------------
# 4. Register idempotent : header + secret_rotated top-level
# ---------------------------------------------------------------------------


class TestDoRegisterIdempotent:
    async def test_do_register_sends_idempotent_header(self, tmp_path, monkeypatch):
        """Chaque POST register porte X-Hub-Register-Idempotent: 1 — un Hub
        récent répond alors sans rotation quand la preuve M2M est valide."""
        _redirect_storage(monkeypatch, tmp_path)
        hub = HubClient()
        hub._credentials = None

        mock_http = MagicMock()
        mock_http.post = AsyncMock(return_value=_legacy_full_response("cid", "sec"))
        hub._get_client = AsyncMock(return_value=mock_http)

        ok = await hub._do_register()

        assert ok is True
        headers = _register_call(mock_http).kwargs.get("headers")
        assert headers is not None
        assert headers.get("X-Hub-Register-Idempotent") == "1"
        assert "Authorization" not in headers, "pas de Bearer sans credentials"

    async def test_do_register_unchanged_keeps_credentials(
        self, tmp_path, monkeypatch
    ):
        """Hub récent, identité prouvée → `secret_rotated: false` TOP-LEVEL
        sans secret dans `credentials` : conserver les credentials mémoire,
        AUCUN save, AUCUNE chaîne de récupération."""
        _redirect_storage(monkeypatch, tmp_path)
        creds_path = tmp_path / ".hub_credentials"
        _write_credentials_file(creds_path, "old-cid\nold-sec\n1.2.2")

        hub = HubClient()
        hub._credentials = HubCredentials(
            client_id="old-cid", client_secret="old-sec"
        )

        mock_http = MagicMock()
        mock_http.post = AsyncMock(
            side_effect=[_token_response(), _idempotent_response()]
        )
        hub._get_client = AsyncMock(return_value=mock_http)

        ok = await hub._do_register()

        assert ok is True
        assert hub._credentials.client_id == "old-cid", "mémoire conservée"
        assert hub._credentials.client_secret == "old-sec"
        assert creds_path.read_text() == "old-cid\nold-sec\n1.2.2", "fichier intact"
        register_calls = [
            c for c in mock_http.post.await_args_list if _register_call_eligible(c)
        ]
        assert len(register_calls) == 1, "aucune chaîne derrière le register"
        assert _regenerate_calls(mock_http) == []

    async def test_do_register_full_response_saves_credentials(
        self, tmp_path, monkeypatch
    ):
        """Vieux Hub : 200 avec client_id + client_secret, clé `secret_rotated`
        ABSENTE → credentials complètes sauvegardées (branche préservée)."""
        _redirect_storage(monkeypatch, tmp_path)
        creds_path = tmp_path / ".hub_credentials"
        _write_credentials_file(creds_path, "old-cid\nold-sec\n1.2.2")

        hub = HubClient()
        hub._credentials = HubCredentials(
            client_id="old-cid", client_secret="old-sec"
        )

        mock_http = MagicMock()
        mock_http.post = AsyncMock(
            side_effect=[
                _token_response(),
                _legacy_full_response("cid-old-hub", "sec-old-hub"),
            ]
        )
        hub._get_client = AsyncMock(return_value=mock_http)

        ok = await hub._do_register()

        assert ok is True
        assert hub._credentials.client_id == "cid-old-hub"
        assert hub._credentials.client_secret == "sec-old-hub"
        assert creds_path.read_text() == (
            f"cid-old-hub\nsec-old-hub\n{APP_VERSION}"
        ), "credentials complètes sauvegardées (compat vieux Hub)"

    async def test_do_register_secret_rotated_true_saves_credentials(
        self, tmp_path, monkeypatch
    ):
        """Marqueur envoyé mais Hub répond `secret_rotated: true` AVEC un
        secret frais (T1, force-replace…) → credentials fraîches sauvegardées
        (le marqueur n'annule pas une rotation réelle)."""
        _redirect_storage(monkeypatch, tmp_path)
        creds_path = tmp_path / ".hub_credentials"
        _write_credentials_file(creds_path, "old-cid\nold-sec\n1.2.2")

        hub = HubClient()
        hub._credentials = HubCredentials(
            client_id="old-cid", client_secret="old-sec"
        )

        mock_http = MagicMock()
        mock_http.post = AsyncMock(
            side_effect=[_token_response(), _rotated_response()]
        )
        hub._get_client = AsyncMock(return_value=mock_http)

        ok = await hub._do_register()

        assert ok is True
        assert hub._credentials.client_id == "cid-rotated"
        assert hub._credentials.client_secret == "sec-rotated"
        assert creds_path.read_text() == (
            f"cid-rotated\nsec-rotated\n{APP_VERSION}"
        ), "credentials fraîches sauvegardées malgré le marqueur"

    async def test_register_unchanged_skips_state_sync(self, tmp_path, monkeypatch):
        """Chemin « inchangé » (secret_rotated: false) : register() ne pousse
        PAS l'état (deps + is_shared) — parallèle du short-circuit Rust, où
        register() n'appelle jamais de sync automatique. Exercé via le chemin
        frais (le seul qui sync après _do_register) : mémoire vivante sans
        fichier → register → 409 → trusted idempotent → reg_ok SANS sync."""
        _redirect_storage(monkeypatch, tmp_path)
        hub = HubClient()
        hub._credentials = HubCredentials(
            client_id="old-cid", client_secret="old-sec"
        )
        # Chemin frais : pas de fichier partagé, pas d'credentials env.
        monkeypatch.setattr(hub, "_load_credentials_from_file", lambda: False)
        monkeypatch.setattr(hub, "_load_credentials_from_env", lambda: False)
        sync_mock = AsyncMock()
        monkeypatch.setattr(hub, "_sync_state_to_hub", sync_mock)
        monkeypatch.setattr(hub, "_save_credentials_to_file", lambda: None)

        mock_http = MagicMock()
        mock_http.post = AsyncMock(
            side_effect=[
                _token_response(),       # mint pré-register (mémoire vivante)
                _fail_response(409),     # register initial → déjà enregistrée
                _idempotent_response(),  # re-register trusted → inchangé
            ]
        )
        hub._get_client = AsyncMock(return_value=mock_http)

        ok = await hub.register()

        assert ok is True
        assert hub._credentials.client_id == "old-cid", "mémoire conservée"
        sync_mock.assert_not_awaited(), "aucun sync d'état sur chemin inchangé"
        assert _regenerate_calls(mock_http) == []

    async def test_register_rotation_still_syncs_state(self, tmp_path, monkeypatch):
        """Non-régression : un register frais AVEC rotation (credentials
        fraîches) continue de pousser l'état après le succès."""
        _redirect_storage(monkeypatch, tmp_path)
        hub = HubClient()
        hub._credentials = HubCredentials(
            client_id="old-cid", client_secret="old-sec"
        )
        # Chemin frais (le seul qui sync après _do_register) : pas de fichier,
        # pas d'credentials env.
        monkeypatch.setattr(hub, "_load_credentials_from_file", lambda: False)
        monkeypatch.setattr(hub, "_load_credentials_from_env", lambda: False)
        sync_mock = AsyncMock()
        monkeypatch.setattr(hub, "_sync_state_to_hub", sync_mock)
        monkeypatch.setattr(hub, "_save_credentials_to_file", lambda: None)

        mock_http = MagicMock()
        mock_http.post = AsyncMock(
            side_effect=[_token_response(), _rotated_response()]
        )
        hub._get_client = AsyncMock(return_value=mock_http)

        ok = await hub.register()

        assert ok is True
        sync_mock.assert_awaited_once(), "sync d'état préservé sur rotation"


# ---------------------------------------------------------------------------
# 5. Cooldown resync (constante extraite)
# ---------------------------------------------------------------------------


class TestAtomicTmpPath:
    """Revue : suffixe tmp unique inter-conteneurs — les PIDs peuvent être
    ÉGAUX (namespaces séparés, boot simultané), le tmp doit porter un
    composant unique (uuid4 hex 32, parité Rust `Uuid::new_v4().simple()`)."""

    def test_format_contains_unique_component(self, monkeypatch):
        """Pid forcé IDENTIQUE sur deux appels (mimique inter-conteneurs) :
        les deux noms de tmp restent distincts, pattern
        `<cible>.tmp.<pid>.<uuid4 hex 32>`."""
        monkeypatch.setattr(hc.os, "getpid", lambda: 4242)
        target = Path("/data/storage/.hub_credentials")

        t1 = hc._atomic_tmp_path(target)
        t2 = hc._atomic_tmp_path(target)

        assert t1.name.startswith(".hub_credentials.tmp.4242.")
        unique1 = t1.name.rsplit(".", 1)[1]
        assert len(unique1) == 32, "composant unique uuid4 hex 32"
        assert all(c in "0123456789abcdef" for c in unique1)
        assert t1.parent == target.parent, "tmp dans le même répertoire (rename atomique)"
        assert t1 != t2, "deux saves successifs à pid égal ne partagent pas de tmp"

    def test_auth_cache_same_format(self, monkeypatch):
        """Parité du format exact côté auth.py (cache JWKS)."""
        monkeypatch.setattr(hc.os, "getpid", lambda: 4242)
        target = Path("/data/storage/hub_jwks_cache.json")

        t1 = auth_module._atomic_tmp_path(target)
        t2 = auth_module._atomic_tmp_path(target)

        assert t1.name.startswith("hub_jwks_cache.json.tmp.4242.")
        assert len(t1.name.rsplit(".", 1)[1]) == 32
        assert t1 != t2


class TestResyncFlockContention:
    async def test_resync_flock_does_not_block_event_loop(
        self, tmp_path, monkeypatch
    ):
        """Revue : l'acquisition bloquante du flock resync doit être déportée
        hors de l'event loop (asyncio.to_thread) — un LOCK_EX sync gèlerait
        l'API pendant toute la contention. Calibration : un thread externe
        tient le lock 2,6 s (au-delà du sleep(2) interne du resync) → fenêtre
        de blocage [2,0 s ; 2,6 s] : l'event loop doit continuer à exécuter
        des tâches PENDANT cette fenêtre."""
        _redirect_storage(monkeypatch, tmp_path)
        lock_path = tmp_path / ".hub_register.lock"
        release = threading.Event()
        holder_ready = threading.Event()

        def hold_lock():
            fd = os.open(lock_path, os.O_CREAT | os.O_RDWR)
            try:
                fcntl.flock(fd, fcntl.LOCK_EX)
                holder_ready.set()
                # Tenu 2,6 s : le resync (sleep 2 s interne) bloquera dessus
                # entre t=2,0 s et t=2,6 s.
                release.wait(timeout=2.6)
                fcntl.flock(fd, fcntl.LOCK_UN)
            finally:
                os.close(fd)

        thread = threading.Thread(target=hold_lock, daemon=True)
        thread.start()
        assert holder_ready.wait(timeout=2), "lock externe posé"

        try:
            hub = HubClient()
            hub._credentials = HubCredentials(
                client_id="cid-a", client_secret="sec-a"
            )
            # Fichier partagé ≠ mémoire → adoption APRÈS le flock (aucun POST).
            with open(tmp_path / ".hub_credentials", "w") as f:
                f.write("cid-b\nsec-b\n1.0.0")

            mock_http = MagicMock()
            mock_http.post = AsyncMock(return_value=_fail_response())
            hub._get_client = AsyncMock(return_value=mock_http)

            t0 = asyncio.get_running_loop().time()
            tick_times: list[float] = []

            async def ticker():
                # Battements de l'event loop pendant toute la contention.
                while (asyncio.get_running_loop().time() - t0) < 3.0:
                    await asyncio.sleep(0.05)
                    tick_times.append(asyncio.get_running_loop().time() - t0)

            ticker_task = asyncio.create_task(ticker())
            ok = await hub._recover_credentials()
            await ticker_task

            assert ok is True, "resync réussit après libération du lock"
            assert hub._credentials.client_id == "cid-b", "adoption après flock"
            assert mock_http.post.await_count == 0, "adoption sans réseau"
            # L'event loop a-t-elle vécu PENDANT la fenêtre de blocage ?
            completed_in_window = [
                t for t in tick_times if 2.15 < t < 2.55
            ]
            assert len(completed_in_window) >= 1, (
                f"l'event loop doit rester vivante pendant le flock bloquant "
                f"(ticks dans la fenêtre : {completed_in_window})"
            )
        finally:
            release.set()
            thread.join(timeout=3)


class TestResyncCooldown:
    def test_cooldown_constant_is_30(self):
        """Parité : cooldown 30 s extrait en constante module-level."""
        assert hc._RESYNC_COOLDOWN_SECONDS == 30

    async def test_auto_resync_respects_cooldown(self, tmp_path, monkeypatch):
        """Resync il y a < 30 s → ignoré, AUCUN appel réseau (log inchangé)."""
        _redirect_storage(monkeypatch, tmp_path)
        hub = HubClient()
        hub._credentials = HubCredentials(client_id="cid", client_secret="sec")
        hub._last_resync_attempt = datetime.now(timezone.utc) - timedelta(seconds=29)

        mock_http = MagicMock()
        mock_http.post = AsyncMock(return_value=_fail_response())
        hub._get_client = AsyncMock(return_value=mock_http)

        ok = await hub._auto_resync()

        assert ok is False
        assert mock_http.post.await_count == 0, "cooldown actif → aucun appel"
