# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""Middlewares transverses du socle (opt-out non prévu : comportement standard)."""
import logging

from starlette.responses import JSONResponse

logger = logging.getLogger(__name__)


class CatchExceptionsMiddleware:
    """Toute exception non gérée renvoie un 500 JSON via la pile normale.

    Ajouté APRÈS CORSMiddleware par `create_app` (donc plus externe) : la
    réponse 500 retraverse CORS et porte les en-têtes. Sinon un 500 backend
    apparaît côté navigateur comme « CORS Missing Allow Origin » et masque
    la vraie panne.

    Porté de exemple-app 0.21.3 (main.py) — upstream vague B8.
    """

    def __init__(self, app):
        self.app = app

    async def __call__(self, scope, receive, send):
        if scope["type"] != "http":
            await self.app(scope, receive, send)
            return
        try:
            await self.app(scope, receive, send)
        except Exception:
            logger.exception(
                "Erreur non gérée sur %s %s", scope.get("method"), scope.get("path")
            )
            response = JSONResponse(status_code=500, content={"detail": "Erreur interne du serveur"})
            await response(scope, receive, send)
