# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""
Client Hub Transfert (service partagé de transfert de fichiers) — module OPT-IN.

Activé par `HUB_TRANSFERT_ENABLED=true` (défaut : désactivé, pattern VPN).
Réutilise le singleton `hub_client` : discovery du service, token M2M,
client httpx partagé. N'utilise PAS `call_discovered_service` (retour
JSON forcé, timeout 30 s) : ce module gère du binaire avec timeout dédié.

Contrat dispatch M2M du service :
- POST /api/dispatch/m2m/flux/{flux_id}/push   (multipart: file)
- GET  /api/dispatch/m2m/flux                  (mes flux)
- GET  /api/dispatch/m2m/transfers/{id}        (statut)
Headers : Authorization Bearer + X-App-Slug (slug de l'app appelante).
"""
import asyncio
import logging
import mimetypes
from pathlib import Path
from typing import Optional

import httpx

from hub_socle.config import get_settings
from hub_socle.hub_client import hub_client

logger = logging.getLogger(__name__)

DEFAULT_TIMEOUT = 300.0  # binaire : généreux par défaut (design §2)


class HubTransfertError(Exception):
    """Échec d'un appel au service Hub Transfert (statut HTTP + détail)."""

    def __init__(self, status: int, detail: str):
        self.status = status
        self.detail = detail
        super().__init__(f"hub_transfert: HTTP {status} — {detail}")


class HubTransfertDisabledError(HubTransfertError):
    """Module désactivé : HUB_TRANSFERT_ENABLED=false."""

    def __init__(self):
        super().__init__(0, "module désactivé — activer HUB_TRANSFERT_ENABLED=true")


def _require_enabled() -> None:
    if not get_settings().HUB_TRANSFERT_ENABLED:
        raise HubTransfertDisabledError()


async def _resolve(slug: Optional[str] = None) -> tuple[str, str]:
    """Résout le service transfert → (api_url, token M2M)."""
    settings = get_settings()
    slug = slug or settings.HUB_TRANSFERT_SLUG
    service = await hub_client.get_service_by_slug(slug)
    if not service:
        service = await hub_client.get_service_by_slug(slug, force_refresh=True)
    if not service or not service.api_url:
        raise HubTransfertError(0, f"service '{slug}' introuvable (discovery)")
    token = await hub_client.get_m2m_token()
    if not token:
        raise HubTransfertError(0, "token M2M indisponible")
    return service.api_url.rstrip("/"), token


def _headers(token: str) -> dict:
    return {
        "Authorization": f"Bearer {token}",
        "X-App-Slug": get_settings().APP_SLUG,
    }


async def _request(method: str, url: str, *, token: str, timeout: float,
                   **kwargs) -> httpx.Response:
    """Requête authentifiée directe via le client httpx partagé de hub_client."""
    client = await hub_client._get_client()
    response = await client.request(method, url, headers=_headers(token),
                                    timeout=timeout, **kwargs)
    if response.status_code == 401:  # token expiré → resync → 1 retry
        # Resync gardé, conclusion unique de son échec chez le client
        # (armement du coupe-circuit, ERROR informatif, hooks) : l'appel
        # reste alors en échec explicite pour l'appelant.
        if await hub_client._resync_after_401(hub_client._secret_in_memory(), mint_refused=False):
            token = await hub_client.get_m2m_token()
            response = await client.request(method, url, headers=_headers(token),
                                            timeout=timeout, **kwargs)
    if response.status_code >= 400:
        raise HubTransfertError(response.status_code, response.text[:300])
    return response


async def _push_simple(api_url: str, token: str, flux_id: str, path: Path,
                       filename: str, timeout: float) -> dict:
    url = f"{api_url}/api/dispatch/m2m/flux/{flux_id}/push"
    mime = mimetypes.guess_type(filename)[0] or "application/octet-stream"
    with open(path, "rb") as fh:
        files = {"file": (filename, fh, mime)}
        client = await hub_client._get_client()
        response = await client.post(url, headers=_headers(token), files=files,
                                     timeout=timeout)
        if response.status_code == 401 and await hub_client._resync_after_401(
                hub_client._secret_in_memory(), mint_refused=False):
            token = await hub_client.get_m2m_token()
            fh.seek(0)
            response = await client.post(url, headers=_headers(token), files=files,
                                         timeout=timeout)
    if response.status_code >= 400:
        raise HubTransfertError(response.status_code, response.text[:300])
    return response.json()


CHUNK_SIZE = 5 * 1024 * 1024  # 5 MiB par chunk


async def _upload_chunked(api_url: str, token: str, path: Path,
                          filename: str, timeout: float) -> dict:
    """Upload sessionné pour les gros fichiers (design §2 : seuil 50 Mo)."""
    total = path.stat().st_size
    mime = mimetypes.guess_type(filename)[0] or "application/octet-stream"
    client = await hub_client._get_client()

    create = await _request(
        "POST", f"{api_url}/api/transfers/upload-sessions", token=token,
        timeout=timeout,
        json={"title": filename, "total_size": total, "chunk_size": CHUNK_SIZE,
              "files": [{"path": filename, "size": total, "mime_type": mime}]})
    session = create.json()
    session_id = session["id"]
    file_id = session["files"][0]["id"]
    chunk_size = session.get("chunk_size") or CHUNK_SIZE

    try:
        with open(path, "rb") as fh:
            index = 0
            while True:
                chunk = fh.read(chunk_size)
                if not chunk:
                    break
                url = (f"{api_url}/api/transfers/upload-sessions/"
                       f"{session_id}/files/{file_id}/chunks/{index}")
                resp = await client.put(url, headers=_headers(token),
                                        content=chunk, timeout=timeout)
                if resp.status_code >= 400:
                    raise HubTransfertError(resp.status_code, resp.text[:300])
                index += 1
        complete = await _request(
            "POST", f"{api_url}/api/transfers/upload-sessions/{session_id}/complete",
            token=token, timeout=timeout)
        return complete.json()
    except Exception:
        # session orpheline → nettoyage best-effort
        try:
            await _request("DELETE",
                           f"{api_url}/api/transfers/upload-sessions/{session_id}",
                           token=token, timeout=timeout)
        except Exception:
            logger.warning("nettoyage session %s échoué", session_id)
        raise


async def upload_file(flux_id: str, file_path, *, filename: Optional[str] = None,
                      chunk_threshold: int = 50 * 1024 * 1024,
                      timeout: float = DEFAULT_TIMEOUT) -> dict:
    """Pousse un fichier dans un flux dispatch.

    En-dessous de `chunk_threshold` : push multipart simple.
    Au-dessus : upload sessionné chunké (voir `_upload_chunked`, Task 4).
    """
    _require_enabled()
    path = Path(file_path)
    if not path.is_file():
        raise FileNotFoundError(str(path))
    api_url, token = await _resolve()
    filename = filename or path.name
    if path.stat().st_size > chunk_threshold:
        return await _upload_chunked(api_url, token, path, filename, timeout)
    return await _push_simple(api_url, token, flux_id, path, filename, timeout)


async def list_flux() -> list[dict]:
    """Mes flux dispatch (X-App-Slug)."""
    _require_enabled()
    api_url, token = await _resolve()
    response = await _request("GET", f"{api_url}/api/dispatch/m2m/flux",
                              token=token, timeout=DEFAULT_TIMEOUT)
    return response.json()


TERMINAL_STATUSES = {"sent", "dead", "delivered", "failed", "error", "cancelled"}
_SUCCESS_STATUSES = {"sent", "delivered"}


async def transfer_status(transfer_id: str) -> dict:
    """Statut d'un transfer dispatch (X-App-Slug)."""
    _require_enabled()
    api_url, token = await _resolve()
    response = await _request(
        "GET", f"{api_url}/api/dispatch/m2m/transfers/{transfer_id}",
        token=token, timeout=DEFAULT_TIMEOUT)
    return response.json()


async def download_file(transfer_id: str, dest_path, *,
                        timeout: float = DEFAULT_TIMEOUT) -> Path:
    """Télécharge un transfer en streaming vers dest_path."""
    _require_enabled()
    api_url, token = await _resolve()
    url = f"{api_url}/api/transfers/{transfer_id}/download"
    dest = Path(dest_path)
    dest.parent.mkdir(parents=True, exist_ok=True)
    client = await hub_client._get_client()
    async with client.stream("GET", url, headers=_headers(token),
                             timeout=timeout) as response:
        if response.status_code >= 400:
            body = (await response.aread())[:300]
            raise HubTransfertError(response.status_code,
                                    body.decode(errors="replace"))
        with open(dest, "wb") as out:
            async for chunk in response.aiter_bytes(1024 * 1024):
                out.write(chunk)
    return dest


async def wait_transfer(transfer_id: str, *, timeout: float = 60.0,
                        poll: float = 2.0) -> dict:
    """Poll le statut jusqu'à un état terminal ou timeout."""
    _require_enabled()
    deadline = asyncio.get_event_loop().time() + timeout
    while True:
        status = await transfer_status(transfer_id)
        state = status.get("status", "")
        if state in TERMINAL_STATUSES:
            if state not in _SUCCESS_STATUSES:
                raise HubTransfertError(0, f"transfer {transfer_id} en échec: {state}")
            return status
        if asyncio.get_event_loop().time() >= deadline:
            raise HubTransfertError(0, f"timeout — transfer {transfer_id} non terminal (poll {poll}s)")
        await asyncio.sleep(poll)
