# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""Re-synchro périodique des certs HTTPS émis par la PKI du HUB.

Au démarrage puis toutes les 6h (si HTTPS_ENABLED) :
1. POST /api/apps/cert/issue avec le token M2M de l'app.
2. Comparaison avec ssl/ ; réécriture + reload nginx si différence.
Le renouvellement du cert du HUB (changement d'IP, rotation de CA) se
propage donc automatiquement, sans intervention manuelle.

Reload nginx — choix documenté :
- Le répertoire ssl/ est un volume partagé hôte ↔ frontend (./ssl:/etc/nginx/ssl)
  et hôte ↔ backend (./ssl:/app/ssl) : la réécriture des fichiers est visible
  du conteneur frontend.
- Le backend n'a PAS accès au socket Docker (cap_drop ALL) : un `docker exec`
  depuis le conteneur backend est impossible. On tente quand même `docker exec`
  en best-effort (utile en dev, quand le backend tourne sur l'hôte avec la CLI
  docker). Si ça échoue : les nouveaux certs seront chargés par nginx à son
  prochain restart — on log un avertissement « restart requis ».
"""
import asyncio
import logging
import os
import stat
import subprocess
from pathlib import Path
from typing import Optional

logger = logging.getLogger("cert_sync")

CERT_FILES = {"cert": "server.crt", "key": "server.key", "ca": "ca.crt"}
SYNC_INTERVAL_SECONDS = 6 * 3600


def _get_ssl_dir() -> Path:
    """Répertoire ssl/ où réécrire les certificats.

    - En conteneur : SSL_DIR=/app/ssl (volume ./ssl:/app/ssl, docker-compose.yml) ;
      /app/ssl reste le candidat explicite si la variable manque.
    - Sur l'hôte : ssl/ dans le CWD (racine du dépôt), à défaut ancres package.
    """
    env_dir = os.environ.get("SSL_DIR")
    if env_dir:
        return Path(env_dir)
    docker_dir = Path("/app/ssl")
    if docker_dir.is_dir():
        return docker_dir
    cwd_dir = Path.cwd() / "ssl"
    if cwd_dir.is_dir():
        return cwd_dir
    return Path(__file__).resolve().parent.parent / "ssl"


def _same_content(directory: Path, filename: str, expected: str) -> bool:
    f = directory / filename
    return f.exists() and f.read_text() == expected


def _write_if_changed(directory: Path, filename: str, content: str) -> bool:
    if _same_content(directory, filename, content):
        return False
    (directory / filename).write_text(content)
    return True


def _log_ssl_not_writable(directory: Path) -> None:
    """Log explicite quand ssl/ n'est pas inscriptible par l'UID de l'API.

    Sans ce diagnostic, la panne ne ressort qu'en traceback générique toutes
    les 6h (cert_sync_loop) : le lien « volume partagé → propriété » n'apparaît
    pas. Cause historique (incident) : certs générés en ROOT par l'entrypoint
    frontend dans le bind partagé (server.key root:root 0600) → PermissionError
    au read/write de cert_sync (appuser).
    """
    uid = os.getuid()
    try:
        st = directory.stat()
        detail = (
            f"uid_propriétaire={st.st_uid} gid={st.st_gid} "
            f"mode={stat.filemode(st.st_mode)}"
        )
    except OSError as exc:
        detail = f"stat impossible ({exc})"
    logger.error(
        "❌ ssl/ non inscriptible par l'UID de l'API (uid=%s) : %s [%s]. "
        "Les certs HTTPS ne seront PAS renouvelés tant que la propriété du "
        "volume partagé n'est pas corrigée (côté hôte : chown -R %s:%s '%s' ; "
        "ou restart du backend — le socle-entrypoint répare les volumes).",
        uid, directory, detail, uid, uid, directory,
    )


def _reload_nginx() -> None:
    """Reload nginx dans le conteneur frontend (best-effort).

    Ne fonctionne que si la CLI docker est disponible (backend sur l'hôte,
    typiquement en dev). En conteneur (prod), pas de socket docker :
    les certs réécrits seront pris en compte au restart du frontend.
    """
    from hub_socle.config import get_settings
    container = f"{get_settings().APP_SLUG}-frontend"
    try:
        result = subprocess.run(
            ["docker", "exec", container, "nginx", "-s", "reload"],
            capture_output=True, timeout=10,
        )
        if result.returncode == 0:
            logger.info(f"🔄 nginx reloadé ({container})")
        else:
            logger.warning(
                f"⚠️ Reload nginx impossible (rc={result.returncode}) — "
                f"restart du conteneur frontend requis pour charger les nouveaux certs"
            )
    except Exception:
        logger.warning(
            "⚠️ Reload nginx impossible (pas de CLI docker / dev local ?) — "
            "restart du conteneur frontend requis pour charger les nouveaux certs"
        )


async def sync_certs_once() -> bool:
    """Récupère le cert auprès du HUB, réécrit ssl/ si différent.

    Returns:
        True si des fichiers ont été réécrits, False sinon (y compris erreur).
    """
    from hub_socle.hub_client import hub_client
    data = await hub_client.fetch_app_cert()
    if not data:
        return False
    ssl_dir = _get_ssl_dir()
    try:
        ssl_dir.mkdir(parents=True, exist_ok=True)
        changed = False
        for field, filename in CERT_FILES.items():
            if data.get(field):
                changed = _write_if_changed(ssl_dir, filename, data[field]) or changed
    except PermissionError:
        # Panne immédiatement diagnostiable (propriété du volume partagé)
        # au lieu d'un traceback générique repris toutes les 6h.
        _log_ssl_not_writable(ssl_dir)
        return False
    if changed:
        logger.info("🔐 Certificats HTTPS re-synchronisés depuis le HUB")
        _reload_nginx()
    return changed


async def cert_sync_loop():
    """Boucle de fond : synchro immédiate au démarrage puis toutes les 6h.

    No-op par itération si HTTPS_ENABLED est false (vérifié à chaque cycle
    pour réagir à un changement de config sans redémarrage).
    """
    from hub_socle.config import get_settings
    while True:
        try:
            if get_settings().HTTPS_ENABLED:
                await sync_certs_once()
        except Exception:
            logger.exception("cert_sync: échec du cycle (réessai dans 6h)")
        await asyncio.sleep(SYNC_INTERVAL_SECONDS)
