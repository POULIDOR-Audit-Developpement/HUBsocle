# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""Endpoints socle : santé, version, config, rôles, outbox admin."""
import logging
from datetime import datetime, timezone
from typing import Any

from fastapi import APIRouter, Depends, HTTPException, Request
from fastapi.responses import JSONResponse
from sqlalchemy import text
from sqlalchemy.ext.asyncio import AsyncSession

from hub_socle.auth import get_current_user, hub_auth, require_role, require_service_account, TokenPayload
from hub_socle.config import get_settings, APP_VERSION
from hub_socle.database import get_db
from hub_socle.hub_client import hub_client
from hub_socle.outbox import outbox_service
from hub_socle.schemas_core import UserInfo

router = APIRouter()
settings = get_settings()
logger = logging.getLogger(__name__)


@router.get("/api/health", tags=["Public"])
async def health_check(request: Request):
    # Santé véridique : enregistrée (flag lifespan, figé au boot) ET canal
    # M2M disponible. Un mint refusé (403 SA désactivé — app pending sur Hub
    # strict — ou 401) laissait is_registered=True alors que l'app ne peut
    # pas parler au Hub : faux vert.
    hub_connected = getattr(request.app.state, "is_registered", False) and not hub_client.is_m2m_unavailable
    startup_time = getattr(request.app.state, "startup_time", None)
    uptime = (datetime.now(timezone.utc) - startup_time).total_seconds() if startup_time else None
    return {
        "status": "healthy",
        "app": settings.APP_SLUG,
        "version": APP_VERSION,
        "socle_version": getattr(request.app.state, "socle_version", None),
        "timestamp": datetime.now(timezone.utc).isoformat(),
        "uptime_seconds": uptime,
        "hub_connected": hub_connected,
    }


@router.get("/api/health/detailed", tags=["Public"])
async def health_check_detailed(request: Request):
    """
    Health check détaillé avec informations sur les dépendances.
    Utile pour le monitoring avancé et le debugging.
    """
    now = datetime.now(timezone.utc)
    startup_time = getattr(request.app.state, 'startup_time', None)
    uptime_seconds = (now - startup_time).total_seconds() if startup_time else None

    # État de la connexion Hub
    hub_registered = hub_client.is_registered
    # Santé véridique (parité /api/health) : enregistrée ET canal M2M
    # disponible — un mint refusé (403/401) ne doit pas reporter un faux vert.
    hub_connected = hub_registered and not hub_client.is_m2m_unavailable
    hub_can_authenticate = bool(hub_auth._jwks_available)
    m2m_token_available = None
    if settings.IS_SHARED and hub_registered:
        try:
            token = await hub_client.get_m2m_token()
            m2m_token_available = token is not None
        except Exception:
            pass

    # Services découverts — lecture LIVE (comme /api/m2m/discover) tant que
    # l'app est enregistrée. Valeur figée au démarrage (app.state) utilisée
    # uniquement en fallback si l'appel live échoue (Hub injoignable).
    discovered_services = []
    discovered_count = 0
    if hub_client.is_registered:
        try:
            discovered_services = await hub_client.list_discovered_services()
            discovered_count = len(discovered_services)
        except Exception as e:
            discovered_count = getattr(request.app.state, "discovered_services_count", 0)
            logger.warning(
                f"⚠️ Découverte live impossible pour health/detailed, "
                f"fallback state démarrage ({discovered_count}): {e}"
            )
    services_cache_age = None
    if hub_client._discovered_services_fetched_at:
        services_cache_age = (now - hub_client._discovered_services_fetched_at).total_seconds()

    # Statut du cache JWKS
    jwks_cache_status = hub_auth.get_jwks_cache_status()

    # Statistiques outbox
    outbox_stats = await outbox_service.get_stats()

    return {
        "status": "healthy" if hub_connected else "degraded",
        "app": {
            "slug": settings.APP_SLUG,
            "name": settings.APP_NAME,
            "version": APP_VERSION,
        },
        "timestamp": now.isoformat(),
        "uptime_seconds": uptime_seconds,
        "hub": {
            "connected": hub_connected,
            "can_authenticate": hub_can_authenticate,
            "m2m_token_available": m2m_token_available,
            "api_url": settings.hub_api_url,
        },
        "services": {
            "discovered_count": discovered_count,
            "cache_age_seconds": services_cache_age,
            "services": [
                {"slug": s.slug, "status": s.status, "is_healthy": s.is_healthy}
                for s in discovered_services[:10]
            ]
        },
        "outbox": outbox_stats,
        "jwks_cache": jwks_cache_status,
        "config": {
            "is_shared": settings.IS_SHARED,
            "debug": settings.DEBUG,
        }
    }


@router.get("/api/health/hub/jwks", tags=["Public"])
async def health_hub_jwks():
    """
    Statut du cache JWKS (mémoire + disque).

    Permet de diagnostiquer l'état du système d'authentification :
    - Cache mémoire : clés JWKS en RAM (TTL 30 min)
    - Cache persistant : clés sauvegardées sur disque (max 7 jours)
    - Fallback PEM : clé publique statique

    Returns:
        dict avec le statut détaillé du cache JWKS
    """
    return hub_auth.get_jwks_cache_status()


@router.post("/api/health/hub/jwks/refresh", tags=["Admin"])
async def health_hub_jwks_refresh(user: TokenPayload = Depends(require_role("admin"))):
    """
    Force le rafraîchissement du cache JWKS.
    Réservé aux admins pour éviter les abus (rate limiting implicite).

    Utile pour :
    - Forcer la récupération des clés après rotation
    - Tester la connectivité avec le Hub
    - Rétablir le cache après une indisponibilité du Hub

    Returns:
        dict avec le résultat du rafraîchissement
    """
    return await hub_auth.refresh_jwks_cache()


@router.get("/api/version", tags=["Public"])
async def get_version(request: Request):
    return {
        "version": APP_VERSION,
        "socle_version": getattr(request.app.state, "socle_version", None),
        "app": settings.APP_SLUG,
        "name": settings.APP_NAME,
    }


@router.get("/api/config", tags=["Public"])
async def get_public_config():
    return {
        "app_slug": settings.APP_SLUG,
        "app_name": settings.APP_NAME,
        "hub_frontend_url": settings.hub_frontend_url,
        "hub_api_url": settings.hub_api_url,
        "api_url": settings.api_url,
    }


@router.get("/api/public", tags=["Public"])
async def public_endpoint():
    return {"message": "Cet endpoint est accessible à tous", "authenticated": False}


@router.get("/api/protected", tags=["Protected"])
async def protected_endpoint(user: TokenPayload = Depends(get_current_user)):
    return {"message": "Bienvenue ! Vous êtes authentifié.", "user": user.sub,
            "app_role": user.get_app_role(settings.APP_SLUG), "token_type": user.token_type}


@router.get("/api/me", response_model=UserInfo, tags=["Protected"])
async def get_current_user_info(user: TokenPayload = Depends(get_current_user)):
    return UserInfo(username=user.sub, app_role=user.get_app_role(settings.APP_SLUG),
                    is_service_account=user.is_service_account())


@router.get("/api/viewer-only", tags=["Roles"])
async def viewer_endpoint(user: TokenPayload = Depends(require_role("viewer"))):
    return {"message": "Accès viewer accordé", "user": user.sub,
            "role": user.get_app_role(settings.APP_SLUG)}


@router.get("/api/user-only", tags=["Roles"])
async def user_endpoint(user: TokenPayload = Depends(require_role("user"))):
    return {"message": "Accès user accordé", "user": user.sub,
            "role": user.get_app_role(settings.APP_SLUG)}


@router.get("/api/manager-only", tags=["Roles"])
async def manager_endpoint(user: TokenPayload = Depends(require_role("manager"))):
    return {"message": "Accès manager accordé", "user": user.sub,
            "role": user.get_app_role(settings.APP_SLUG)}


@router.get("/api/admin-only", tags=["Roles"])
async def admin_endpoint(user: TokenPayload = Depends(require_role("admin"))):
    return {"message": "Accès admin accordé", "user": user.sub,
            "role": user.get_app_role(settings.APP_SLUG)}


@router.get("/api/service-only", tags=["Roles"])
async def service_endpoint(user: TokenPayload = Depends(require_service_account())):
    return {"message": "Accès service account accordé", "service": user.sub,
            "token_type": user.token_type}


@router.get("/api/outbox/stats", tags=["Admin"])
async def outbox_stats(user: TokenPayload = Depends(require_role("admin"))):
    return await outbox_service.get_stats()


@router.post("/api/outbox/{msg_id}/retry", tags=["Admin"])
async def outbox_retry(msg_id: int, user: TokenPayload = Depends(require_role("admin"))):
    success = await outbox_service.retry_failed_message(msg_id)
    if success:
        return {"success": True, "message": f"Message #{msg_id} remis en file d'attente"}
    raise HTTPException(status_code=404, detail=f"Message #{msg_id} introuvable ou pas en échec")


@router.post("/api/outbox/cleanup", tags=["Admin"])
async def outbox_cleanup(user: TokenPayload = Depends(require_role("admin"))):
    await outbox_service.cleanup_old_messages()
    return {"success": True, "message": "Nettoyage effectué"}


@router.get("/api/migrations", tags=["Admin"])
async def list_migrations(
    db: AsyncSession = Depends(get_db),
    user: TokenPayload = Depends(require_role("admin")),
):
    """Liste les migrations appliquées (table schema_migrations).

    Visibilité directe de l'état des migrations d'une app (socle 090+ et
    métier 001-08x), notamment après une montée de version du socle.
    """
    result = await db.execute(
        text("SELECT version, filename, applied_at FROM schema_migrations ORDER BY version")
    )
    rows = result.fetchall()
    return {
        "count": len(rows),
        "migrations": [
            {
                "version": row[0],
                "filename": row[1],
                "applied_at": row[2].isoformat() if hasattr(row[2], "isoformat") else row[2],
            }
            for row in rows
        ],
    }
