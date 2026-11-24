# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""
Module d'authentification Hub avec validation JWT et gestion des rôles.

Fonctionnalités :
- Rotation automatique des clés JWKS (plus besoin de redéployer)
- Cache intelligent avec TTL de 30 minutes
- Fallback automatique sur clé PEM si JWKS indisponible
- Persistance du cache JWKS sur disque pour résilience
- Fallback en cascade : JWKS → cache mémoire → cache disque
"""
import jwt
from jwt import PyJWKClient
from fastapi import Depends, HTTPException, status, Request
from fastapi.security import HTTPBearer, HTTPAuthorizationCredentials
from typing import Optional, Callable, Any
from functools import wraps
from dataclasses import dataclass, field
from enum import IntEnum
from pathlib import Path
from datetime import datetime, timedelta, timezone
import logging
import json
import asyncio
import os
import uuid

from cryptography.hazmat.primitives import serialization

from hub_socle.config import get_settings
from hub_socle.hub_client import hub_client

logger = logging.getLogger(__name__)

# Configuration du cache JWKS
JWKS_CACHE_TTL_SECONDS = 1800  # 30 minutes - Cache mémoire avec TTL
PEM_CACHE_TTL_SECONDS = 3600   # 1 heure - Cache pour la clé PEM fallback
PERSISTENT_CACHE_MAX_AGE_DAYS = 7  # 7 jours - Durée max du cache disque

# Chemin du cache persistant
JWKS_PERSISTENT_CACHE_PATH = Path("storage/hub_jwks_cache.json")


class RoleLevel(IntEnum):
    """Niveaux de rôles hiérarchiques."""
    VIEWER = 1
    USER = 2
    MANAGER = 3
    ADMIN = 4
    SERVICE = 3  # Service account = niveau manager


ROLE_MAPPING = {
    "viewer": RoleLevel.VIEWER,
    "user": RoleLevel.USER,
    "manager": RoleLevel.MANAGER,
    "admin": RoleLevel.ADMIN,
    "service": RoleLevel.SERVICE,
}


class JWKSKeyUnknownError(Exception):
    """Le kid du token n'est pas dans le cache local des clés JWKS.

    Levée par decode_token() (sync, sans réseau). Les dépendances async
    (get_current_user) l'interceptent pour rafraîchir le cache HORS de la
    boucle (asyncio.to_thread) puis retenter une seule fois.
    """


def utcnow() -> datetime:
    """Retourne un datetime UTC timezone-aware."""
    return datetime.now(timezone.utc)


def ensure_aware_utc(dt: datetime) -> datetime:
    """Normalise un datetime en UTC timezone-aware (suppose UTC si naive)."""
    if dt.tzinfo is None:
        return dt.replace(tzinfo=timezone.utc)
    return dt.astimezone(timezone.utc)


def _safe_tags(raw: Any) -> Optional[dict[str, list[str]]]:
    """Valide le claim JWT `tags` (dict slug → liste de str).

    Extraction tolérante : type inattendu ou contenu malformé → None
    (jamais d'erreur — les tokens anciens n'ont pas ce claim).
    """
    if not isinstance(raw, dict) or not all(
        isinstance(slug, str)
        and isinstance(values, list)
        and all(isinstance(v, str) for v in values)
        for slug, values in raw.items()
    ):
        return None
    return dict(raw)


def _safe_tags_primary(raw: Any) -> Optional[dict[str, str]]:
    """Valide le claim JWT `tags_primary` (dict slug → str).

    Extraction tolérante : type inattendu ou contenu malformé → None
    (jamais d'erreur — les tokens anciens n'ont pas ce claim).
    """
    if not isinstance(raw, dict) or not all(
        isinstance(slug, str) and isinstance(value, str)
        for slug, value in raw.items()
    ):
        return None
    return dict(raw)


@dataclass
class TokenPayload:
    """Payload décodé du token JWT."""
    sub: str  # Username
    apps: dict[str, str]  # Rôles par application {app_slug: role}
    token_type: str  # "user" ou "service"
    exp: int  # Expiration timestamp
    iat: int  # Issued at timestamp
    jti: str  # Token ID unique
    roles: list = field(default_factory=list)  # Rôles globaux (claim JWT `roles`, compat métier)
    tags: Optional[dict[str, list[str]]] = None  # Préférences {slug: [valeurs]} (claim JWT `tags`)
    tags_primary: Optional[dict[str, str]] = None  # Valeur principale par catégorie (claim JWT `tags_primary`)

    def get_app_role(self, app_slug: str) -> Optional[str]:
        """Retourne le rôle pour une application spécifique."""
        return self.apps.get(app_slug)
    
    def get_app_role_level(self, app_slug: str) -> int:
        """Retourne le niveau de rôle pour une application."""
        role = self.get_app_role(app_slug)
        if role:
            return ROLE_MAPPING.get(role, 0)
        return 0
    
    def is_service_account(self) -> bool:
        """Vérifie si c'est un service account (M2M).

        Trois signaux acceptés : le type de token (`service`/`service_account`),
        le claim global `roles` portant `service_account`, ou un rôle app
        littéral `service` (port app-exemple 2.29.0).
        """
        return (
            self.token_type in ("service", "service_account")
            or "service_account" in self.roles
            or "service" in self.apps.values()
        )


def _atomic_tmp_path(target: Path) -> Path:
    """Chemin tmp unique pour écriture atomique : `<cible>.tmp.<pid>.<uuid4>`.

    Parité exacte avec hub_client._atomic_tmp_path et la crate Rust
    (`Uuid::new_v4().simple()`) — le pid seul ne suffit PAS entre conteneurs
    (namespaces séparés, pids égaux au boot simultané).
    """
    return target.with_name(f"{target.name}.tmp.{os.getpid()}.{uuid.uuid4().hex}")


class HubAuth:
    """
    Gestion de l'authentification via le Hub.
    
    Stratégie de validation JWT :
    1. JWKS (standard OIDC) - Méthode recommandée avec rotation automatique des clés
    2. Clé PEM statique - Fallback si JWKS indisponible
    
    Fonctionnalités de résilience :
    - Cache JWKS mémoire avec TTL de 30 minutes
    - Persistance du cache JWKS sur disque (validité 7 jours)
    - Fallback en cascade : JWKS Hub → cache mémoire → cache disque
    - Pas besoin de redéployer lors de la rotation des clés
    - Reconnexion automatique au Hub après indisponibilité
    
    Note : Le Hub est toujours contacté en HTTP (réseau Docker interne).
    Aucune configuration SSL n'est nécessaire côté backend.
    """
    
    # Délai minimum entre deux tentatives de reconnexion (en secondes)
    RECONNECT_COOLDOWN_SECONDS = 10
    # Nombre max de tentatives de reconnexion avant abandon temporaire
    MAX_RECONNECT_ATTEMPTS = 5
    # Délai après échec de toutes les tentatives (en secondes)
    RECONNECT_BACKOFF_SECONDS = 60
    
    def __init__(self):
        self.settings = get_settings()
        self._jwk_client: Optional[PyJWKClient] = None
        self._public_key: Optional[str] = None
        self._public_key_fetched_at: Optional[datetime] = None
        self._jwks_available: bool = True  # Flag pour le fallback intelligent
        
        # Nouveau: Cache JWKS avec TTL
        self._cached_jwks_keys: Optional[Any] = None  # Clés JWKS en cache mémoire
        self._cached_key_fetched_at: Optional[datetime] = None  # Timestamp du cache mémoire
        self._hub_reachable: bool = True  # État de connectivité du Hub

        # Cache local des clés de signature PAR KID (PEM) — alimenté UNIQUEMENT
        # par les fetchs asynchrones (initialize/refresh, via to_thread) :
        # decode_token() n'effectue JAMAIS d'appel réseau (loop jamais gelée).
        self._jwks_keys_cache: dict = {}
        self._jwks_refresh_lock = asyncio.Lock()
        
        # Reconnexion automatique
        self._reconnect_in_progress: bool = False
        self._last_reconnect_attempt: Optional[datetime] = None
        self._reconnect_attempt_count: int = 0
        self._reconnect_blocked_until: Optional[datetime] = None
    
    def _is_cache_expired(self) -> bool:
        """Vérifie si le cache mémoire JWKS est expiré (TTL 30 min)."""
        if not self._cached_key_fetched_at:
            return True
        elapsed = (utcnow() - self._cached_key_fetched_at).total_seconds()
        return elapsed >= JWKS_CACHE_TTL_SECONDS
    
    def _save_key_to_persistent_cache(self, keys_data: dict) -> bool:
        """
        Sauvegarde les clés JWKS dans le cache persistant sur disque.
        
        Args:
            keys_data: Données des clés JWKS à sauvegarder
            
        Returns:
            True si sauvegarde réussie, False sinon
        """
        try:
            # Créer le répertoire si nécessaire
            JWKS_PERSISTENT_CACHE_PATH.parent.mkdir(parents=True, exist_ok=True)

            cache_data = {
                "keys": keys_data,
                "cached_at": utcnow().isoformat(),
                "hub_url": self.settings.hub_api_internal_url,
            }

            # Écriture atomique : tmp `<cible>.tmp.<pid>.<uuid4>` dans le même
            # répertoire puis os.replace — un lecteur concurrent (autre
            # instance sur un volume partagé) ne lit jamais un JSON déchiré,
            # et un writer concurrent (pid égal inter-conteneurs) ne peut pas
            # intercaler son contenu. Permissions inchangées (open "w"
            # historique). Parité save_persistent_cache de la crate Rust.
            tmp_path = _atomic_tmp_path(JWKS_PERSISTENT_CACHE_PATH)
            try:
                with open(tmp_path, "w") as f:
                    json.dump(cache_data, f, indent=2)
                    f.flush()
                    os.fsync(f.fileno())
                os.replace(tmp_path, JWKS_PERSISTENT_CACHE_PATH)
            except Exception:
                try:
                    tmp_path.unlink(missing_ok=True)
                except Exception:
                    pass
                raise

            logger.info(f"✅ Cache JWKS persistant sauvegardé: {JWKS_PERSISTENT_CACHE_PATH}")
            return True
        except Exception as e:
            logger.warning(f"⚠️ Impossible de sauvegarder le cache JWKS persistant: {e}")
            return False
    
    def _load_key_from_persistent_cache(self) -> Optional[dict]:
        """
        Charge les clés JWKS depuis le cache persistant sur disque.
        
        Valide que le cache n'est pas trop vieux (max 7 jours).
        
        Returns:
            Données des clés JWKS ou None si cache invalide/absent
        """
        try:
            if not JWKS_PERSISTENT_CACHE_PATH.exists():
                logger.debug("Cache JWKS persistant non trouvé")
                return None
            
            with open(JWKS_PERSISTENT_CACHE_PATH, "r") as f:
                cache_data = json.load(f)
            
            # Vérifier l'âge du cache
            cached_at = ensure_aware_utc(datetime.fromisoformat(cache_data.get("cached_at", "")))
            age_days = (utcnow() - cached_at).days
            
            if age_days > PERSISTENT_CACHE_MAX_AGE_DAYS:
                logger.warning(f"⚠️ Cache JWKS persistant trop ancien ({age_days} jours > {PERSISTENT_CACHE_MAX_AGE_DAYS})")
                return None
            
            # Vérifier que c'est le bon Hub
            if cache_data.get("hub_url") != self.settings.hub_api_internal_url:
                logger.warning("⚠️ Cache JWKS persistant provient d'un Hub différent")
                return None
            
            logger.info(f"✅ Cache JWKS persistant chargé (âge: {age_days} jour(s))")
            return cache_data.get("keys")
        except Exception as e:
            logger.warning(f"⚠️ Erreur lecture cache JWKS persistant: {e}")
            return None
    
    def get_jwks_cache_status(self) -> dict:
        """
        Retourne le statut du cache JWKS (mémoire + disque).
        Utilisé par l'endpoint de diagnostic.
        
        Returns:
            dict avec les informations de statut du cache
        """
        memory_cache_age = None
        if self._cached_key_fetched_at:
            memory_cache_age = (utcnow() - self._cached_key_fetched_at).total_seconds()
        
        persistent_cache_info = None
        if JWKS_PERSISTENT_CACHE_PATH.exists():
            try:
                with open(JWKS_PERSISTENT_CACHE_PATH, "r") as f:
                    cache_data = json.load(f)
                cached_at = ensure_aware_utc(datetime.fromisoformat(cache_data.get("cached_at", "")))
                persistent_cache_info = {
                    "exists": True,
                    "cached_at": cached_at.isoformat(),
                    "age_seconds": (utcnow() - cached_at).total_seconds(),
                    "age_days": (utcnow() - cached_at).days,
                    "hub_url": cache_data.get("hub_url"),
                }
            except Exception:
                persistent_cache_info = {"exists": True, "error": "Impossible de lire le cache"}
        else:
            persistent_cache_info = {"exists": False}
        
        return {
            "jwks_available": self._jwks_available,
            "hub_reachable": self._hub_reachable,
            "memory_cache": {
                "has_keys": self._cached_jwks_keys is not None,
                "fetched_at": self._cached_key_fetched_at.isoformat() if self._cached_key_fetched_at else None,
                "age_seconds": memory_cache_age,
                "expired": self._is_cache_expired(),
                "ttl_seconds": JWKS_CACHE_TTL_SECONDS,
            },
            "persistent_cache": persistent_cache_info,
            "pem_fallback": {
                "available": self._public_key is not None,
                "fetched_at": self._public_key_fetched_at.isoformat() if self._public_key_fetched_at else None,
            }
        }
    
    async def initialize(self):
        """
        Initialise l'authentification en récupérant les clés du Hub.
        
        Le cache JWKS a un TTL de 30 minutes, permettant la rotation automatique
        des clés sans redéploiement de l'application.
        
        Stratégie de fallback en cascade :
        1. JWKS depuis le Hub (méthode recommandée)
        2. Cache mémoire (si Hub indisponible)
        3. Cache persistant sur disque (si pas de cache mémoire)
        4. Clé PEM statique (dernier recours)
        """
        # Tentative 1: JWKS (méthode recommandée - standard OIDC)
        try:
            jwks_url = f"{self.settings.hub_api_internal_url}/api/auth/.well-known/jwks.json"
            self._jwk_client = PyJWKClient(
                jwks_url,
                cache_keys=True,
                lifespan=JWKS_CACHE_TTL_SECONDS  # Cache 30 min
            )
            # Test de connexion pour valider que JWKS est accessible
            # ⚡ to_thread : PyJWKClient est synchrone (urllib) — un Hub lent
            # au démarrage ne doit pas geler la boucle asyncio.
            signing_keys = await asyncio.to_thread(self._jwk_client.get_signing_keys)
            self._jwks_available = True
            self._hub_reachable = True
            self._cached_key_fetched_at = utcnow()

            # Remplir le cache local par kid (utilisé par decode_token, sans réseau)
            if signing_keys:
                self._fill_keys_cache(signing_keys)
                keys_data = [{"kid": k.key_id, "key": k.key.public_bytes_raw().hex() if hasattr(k.key, 'public_bytes_raw') else str(k.key)} for k in signing_keys]
                self._save_key_to_persistent_cache({"keys": keys_data, "raw": True})
            
            logger.info(f"✅ Authentification Hub initialisée (JWKS, cache {JWKS_CACHE_TTL_SECONDS}s)")
            return
        except Exception as e:
            logger.warning(f"⚠️ JWKS indisponible depuis le Hub: {e}")
            self._jwk_client = None
            self._jwks_available = False
            self._hub_reachable = False
        
        # Tentative 2: Charger depuis le cache persistant
        persistent_keys = self._load_key_from_persistent_cache()
        if persistent_keys:
            logger.info("✅ Authentification Hub initialisée (cache persistant)")
            self._cached_jwks_keys = persistent_keys
            # On ne peut pas recréer un PyJWKClient depuis le cache, donc on passe au PEM
        
        # Tentative 3: Clé PEM statique (fallback)
        await self._refresh_pem_key()
        if self._public_key:
            logger.info("✅ Authentification Hub initialisée (clé PEM)")
        else:
            # Vérifier si on a au moins le cache persistant
            if persistent_keys:
                logger.warning("⚠️ Authentification Hub en mode dégradé (cache persistant uniquement)")
            else:
                logger.error("❌ Impossible d'initialiser l'authentification Hub")
    
    async def refresh_jwks_cache(self) -> dict:
        """
        Force le rafraîchissement du cache JWKS.
        Appelé par l'endpoint POST /health/hub/jwks/refresh et par les
        dépendances async quand une clé de signature est inconnue.

        ⚡ Non bloquant : le fetch (urllib synchrone) s'exécute via
        asyncio.to_thread ; le verrou évite le stampede si plusieurs
        requêtes découvrent le même kid inconnu en même temps.

        Returns:
            dict avec le statut du rafraîchissement
        """
        async with self._jwks_refresh_lock:
            old_status = {
                "jwks_available": self._jwks_available,
                "hub_reachable": self._hub_reachable,
            }

            # Réinitialiser et tenter de récupérer les clés
            try:
                jwks_url = f"{self.settings.hub_api_internal_url}/api/auth/.well-known/jwks.json"
                self._jwk_client = PyJWKClient(
                    jwks_url,
                    cache_keys=True,
                    lifespan=JWKS_CACHE_TTL_SECONDS
                )
                signing_keys = await asyncio.to_thread(self._jwk_client.get_signing_keys)
                self._jwks_available = True
                self._hub_reachable = True
                self._cached_key_fetched_at = utcnow()

                # Remplir le cache local par kid (decode_token sans réseau)
                if signing_keys:
                    self._fill_keys_cache(signing_keys)

                return {
                    "success": True,
                    "message": "Cache JWKS rafraîchi avec succès",
                    "previous_status": old_status,
                    "new_status": {
                        "jwks_available": self._jwks_available,
                        "hub_reachable": self._hub_reachable,
                        "cached_at": self._cached_key_fetched_at.isoformat(),
                    }
                }
            except Exception as e:
                self._hub_reachable = False
                return {
                    "success": False,
                    "message": f"Impossible de rafraîchir le cache JWKS: {str(e)}",
                    "previous_status": old_status,
                    "new_status": {
                        "jwks_available": self._jwks_available,
                        "hub_reachable": self._hub_reachable,
                    }
                }
    
    async def _refresh_pem_key(self) -> bool:
        """
        Rafraîchit la clé PEM depuis le Hub.
        
        Returns:
            True si la clé a été récupérée, False sinon
        """
        try:
            self._public_key = await hub_client.fetch_public_key()
            if self._public_key:
                self._public_key_fetched_at = utcnow()
                logger.info("✅ Clé PEM récupérée (fallback)")
                return True
        except Exception as e:
            logger.error(f"❌ Erreur récupération clé PEM: {e}")
        return False
    
    def _is_pem_cache_valid(self) -> bool:
        """Vérifie si le cache PEM est encore valide."""
        if not self._public_key or not self._public_key_fetched_at:
            return False
        elapsed = (utcnow() - self._public_key_fetched_at).total_seconds()
        return elapsed < PEM_CACHE_TTL_SECONDS
    
    def _fill_keys_cache(self, signing_keys) -> None:
        """Remplit le cache local {kid: PEM} depuis un jeu de clés JWKS."""
        for k in signing_keys:
            try:
                pem = k.key.public_bytes(
                    serialization.Encoding.PEM,
                    serialization.PublicFormat.SubjectPublicKeyInfo,
                )
                self._jwks_keys_cache[k.key_id] = pem
            except Exception as e:
                logger.warning(f"⚠️ Clé JWKS kid={k.key_id} non cachée: {e}")

    def _decode_with_jwks(self, token: str) -> dict:
        """
        Décode le token avec la clé JWKS du cache LOCAL (par kid).

        ⚡ Aucun réseau : le kid est extrait du header du token (lecture
        locale) et la clé provient de _jwks_keys_cache, alimentée par les
        fetchs asynchrones (initialize / refresh_jwks_cache via to_thread).
        L'ancienne implémentation (PyJWKClient.get_signing_key_from_jwt)
        déclenchait un fetch urllib BLOQUANT dans la boucle asyncio à
        chaque kid inconnu.

        Raises:
            JWKSKeyUnknownError: kid absent du cache (à rafraîchir async)
        """
        try:
            kid = jwt.get_unverified_header(token).get("kid")
        except jwt.PyJWTError:
            kid = None

        key = self._jwks_keys_cache.get(kid) if kid else None
        if key is None:
            raise JWKSKeyUnknownError(
                f"Kid {kid!r} absent du cache JWKS local ({len(self._jwks_keys_cache)} clé(s) en cache)"
            )
        return jwt.decode(
            token,
            key,
            algorithms=["RS256"],
            options={"verify_exp": True}
        )
    
    def _decode_with_pem(self, token: str) -> dict:
        """
        Décode le token avec la clé PEM.
        
        Raises:
            Exception si la clé PEM n'est pas disponible
        """
        if not self._public_key:
            raise ValueError("Clé PEM non disponible")
        return jwt.decode(
            token,
            self._public_key,
            algorithms=["RS256"],
            options={"verify_exp": True}
        )
    
    def decode_token(self, token: str) -> TokenPayload:
        """
        Décode et valide un token JWT.
        
        Stratégie de validation avec fallback en cascade :
        1. Essaie JWKS depuis le Hub (recommandé, cache 30 min)
        2. Si Hub down → utilise le cache mémoire JWKS (même expiré)
        3. Si pas de cache mémoire → utilise le cache persistant disque
        4. Si rien → fallback sur clé PEM
        5. Erreur 503 si aucun fallback disponible
        
        Args:
            token: Token JWT à valider
            
        Returns:
            TokenPayload avec les informations du token
            
        Raises:
            HTTPException: Si le token est invalide ou expiré
        """
        try:
            payload = self._try_decode(token)
            
            return TokenPayload(
                sub=payload.get("sub", ""),
                apps=payload.get("apps", {}),
                token_type=payload.get("type", payload.get("token_type", "user")),
                exp=payload.get("exp", 0),
                iat=payload.get("iat", 0),
                jti=payload.get("jti", ""),
                roles=payload.get("roles", []),
                tags=_safe_tags(payload.get("tags")),
                tags_primary=_safe_tags_primary(payload.get("tags_primary")),
            )
            
        except jwt.ExpiredSignatureError:
            raise HTTPException(
                status_code=status.HTTP_401_UNAUTHORIZED,
                detail="Token expiré",
                headers={"WWW-Authenticate": "Bearer"}
            )
        except jwt.InvalidTokenError as e:
            raise HTTPException(
                status_code=status.HTTP_401_UNAUTHORIZED,
                detail=f"Token invalide: {str(e)}",
                headers={"WWW-Authenticate": "Bearer"}
            )
        except HTTPException:
            raise
        except JWKSKeyUnknownError:
            # Laisse remonter : get_current_user / get_optional_user
            # rafraîchissent le cache JWKS hors boucle puis retentent.
            # (docstring : les appelants sync directs doivent traiter
            # cette exception explicitement.)
            raise
        except Exception as e:
            logger.error(f"❌ Erreur inattendue lors du décodage du token: {e}")
            raise HTTPException(
                status_code=status.HTTP_500_INTERNAL_SERVER_ERROR,
                detail="Erreur interne lors de la validation du token"
            )
    
    def _try_decode(self, token: str) -> dict:
        """
        Tente de décoder le token JWT avec fallback en cascade.

        Stratégies (dans l'ordre) :
        1. JWKS du cache local par kid (SANS réseau — decode_token est sync)
        2. PEM en cache
        3. JWKSKeyUnknownError → les dépendances async rafraîchissent le
           cache hors boucle (to_thread) puis retentent UNE fois
        4. Erreur 503 si aucun fallback disponible

        Returns:
            dict payload du token décodé
        """
        unknown_key_error = None

        # Stratégie 1 : JWKS du cache local (jamais de réseau ici)
        if self._jwk_client and self._jwks_available:
            try:
                payload = self._decode_with_jwks(token)
                self._hub_reachable = True
                self._cached_key_fetched_at = utcnow()
                return payload
            except (jwt.ExpiredSignatureError, jwt.InvalidTokenError):
                # Token invalide/expiré → ne pas traiter comme une erreur JWKS
                raise
            except JWKSKeyUnknownError as e:
                # Clé pas encore en cache : cascade PEM, sinon remontée
                # vers les dépendances async (refresh hors boucle + retry)
                unknown_key_error = e
                self.schedule_reconnect()

        # Stratégie 2: PEM en cache
        if self._public_key:
            if not self._jwks_available:
                self.schedule_reconnect()
            logger.info("⚠️ Fallback sur clé PEM en cache")
            return self._decode_with_pem(token)

        if unknown_key_error is not None:
            raise unknown_key_error

        raise HTTPException(
            status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
            detail="Service d'authentification non disponible (aucun cache JWKS ni clé PEM)"
        )
    
    async def try_restore_jwks(self) -> bool:
        """
        Tente de restaurer la connexion JWKS après un fallback PEM.
        À appeler périodiquement (ex: via un background task).
        
        Returns:
            True si JWKS est de nouveau disponible
        """
        if self._jwks_available:
            return True
        
        try:
            # Réinitialiser le client JWKS
            await self.initialize()
            if self._jwks_available:
                logger.info("✅ JWKS restauré après indisponibilité")
                return True
        except Exception as e:
            logger.debug(f"JWKS toujours indisponible: {e}")
        
        return False
    
    def _can_attempt_reconnect(self) -> bool:
        """
        Vérifie si une tentative de reconnexion est autorisée.
        
        Returns:
            True si reconnexion autorisée, False sinon
        """
        now = utcnow()
        
        # Vérifier si on est en période de blocage (après MAX_RECONNECT_ATTEMPTS échecs)
        if self._reconnect_blocked_until and now < self._reconnect_blocked_until:
            return False
        
        # Réinitialiser le compteur si le blocage est terminé
        if self._reconnect_blocked_until and now >= self._reconnect_blocked_until:
            self._reconnect_blocked_until = None
            self._reconnect_attempt_count = 0
        
        # Vérifier le cooldown entre tentatives
        if self._last_reconnect_attempt:
            elapsed = (now - self._last_reconnect_attempt).total_seconds()
            if elapsed < self.RECONNECT_COOLDOWN_SECONDS:
                return False
        
        return True
    
    async def _trigger_background_reconnect(self) -> None:
        """
        Lance une tentative de reconnexion en arrière-plan.
        Non-bloquante pour ne pas ralentir les requêtes.
        """
        if self._reconnect_in_progress:
            return
        
        if not self._can_attempt_reconnect():
            return
        
        self._reconnect_in_progress = True
        self._last_reconnect_attempt = utcnow()
        self._reconnect_attempt_count += 1
        
        logger.info(f"🔄 Tentative de reconnexion au Hub ({self._reconnect_attempt_count}/{self.MAX_RECONNECT_ATTEMPTS})...")
        
        try:
            # Tenter de réinitialiser l'authentification
            await self.initialize()
            
            if self._jwks_available and self._hub_reachable:
                logger.info("✅ Reconnexion au Hub réussie!")
                self._reconnect_attempt_count = 0
                self._reconnect_blocked_until = None
            else:
                logger.warning(f"⚠️ Reconnexion échouée (tentative {self._reconnect_attempt_count})")
                
                # Si on a atteint le max de tentatives, activer le backoff
                if self._reconnect_attempt_count >= self.MAX_RECONNECT_ATTEMPTS:
                    self._reconnect_blocked_until = utcnow() + timedelta(seconds=self.RECONNECT_BACKOFF_SECONDS)
                    logger.warning(f"⏳ Trop de tentatives échouées, pause de {self.RECONNECT_BACKOFF_SECONDS}s")
        except Exception as e:
            logger.error(f"❌ Erreur lors de la tentative de reconnexion: {e}")
            
            if self._reconnect_attempt_count >= self.MAX_RECONNECT_ATTEMPTS:
                self._reconnect_blocked_until = utcnow() + timedelta(seconds=self.RECONNECT_BACKOFF_SECONDS)
        finally:
            self._reconnect_in_progress = False
    
    def schedule_reconnect(self) -> None:
        """
        Planifie une reconnexion en arrière-plan.
        À appeler quand le Hub est détecté comme indisponible.
        """
        if self._hub_reachable:
            return
        
        try:
            loop = asyncio.get_event_loop()
            if loop.is_running():
                asyncio.create_task(self._trigger_background_reconnect())
            else:
                # En dehors d'une boucle asyncio, ignorer
                pass
        except RuntimeError:
            # Pas de boucle d'événements active, ignorer
            pass


# Instance singleton
hub_auth = HubAuth()

# Security scheme pour Swagger
security_scheme = HTTPBearer(auto_error=False)


async def _decode_token_resilient(token: str) -> TokenPayload:
    """
    Décode un token avec reprise sur clé JWKS inconnue.

    Si decode_token() lève JWKSKeyUnknownError (rotation de clé côté Hub,
    cache pas encore à jour), le cache est rafraîchi HORS de la boucle
    (asyncio.to_thread via refresh_jwks_cache) puis le décodage est
    retenté UNE fois. En échec : 401 propre — jamais de gel de la loop.
    """
    try:
        return hub_auth.decode_token(token)
    except JWKSKeyUnknownError:
        await hub_auth.refresh_jwks_cache()
        try:
            return hub_auth.decode_token(token)
        except JWKSKeyUnknownError as e:
            raise HTTPException(
                status_code=status.HTTP_401_UNAUTHORIZED,
                detail=f"Clé de signature inconnue après rafraîchissement JWKS: {e}",
                headers={"WWW-Authenticate": "Bearer"},
            )


async def get_current_user(
    credentials: Optional[HTTPAuthorizationCredentials] = Depends(security_scheme)
) -> TokenPayload:
    """
    Dépendance FastAPI pour obtenir l'utilisateur courant.
    Requiert un token valide.
    """
    if not credentials:
        raise HTTPException(
            status_code=status.HTTP_401_UNAUTHORIZED,
            detail="Token d'authentification requis",
            headers={"WWW-Authenticate": "Bearer"}
        )

    return await _decode_token_resilient(credentials.credentials)


async def get_current_user_tags(
    current_user: TokenPayload = Depends(get_current_user)
) -> tuple[Optional[dict[str, list[str]]], Optional[dict[str, str]]]:
    """
    Dépendance FastAPI : préférences utilisateur portées par le token JWT.

    Renvoie le couple (tags, tags_primary) décodé du token par
    get_current_user (aucun appel réseau supplémentaire) ; (None, None)
    pour les tokens anciens sans ces claims.
    """
    return (current_user.tags, current_user.tags_primary)


async def get_optional_user(
    credentials: Optional[HTTPAuthorizationCredentials] = Depends(security_scheme)
) -> Optional[TokenPayload]:
    """
    Dépendance FastAPI pour obtenir l'utilisateur courant (optionnel).
    Retourne None si pas de token.
    """
    if not credentials:
        return None
    
    try:
        return await _decode_token_resilient(credentials.credentials)
    except HTTPException:
        return None


def require_role(min_role: str):
    """
    Décorateur/dépendance pour exiger un rôle minimum.
    
    Usage:
        @app.get("/admin")
        async def admin_endpoint(user: TokenPayload = Depends(require_role("admin"))):
            ...
    
    Args:
        min_role: Rôle minimum requis ("viewer", "user", "manager", "admin", "service")

    Raises:
        ValueError: si min_role n'est pas un rôle connu — fail-closed :
            une typo ne doit jamais silencieusement autoriser tout le monde.
    """
    if min_role not in ROLE_MAPPING:
        raise ValueError(
            f"require_role({min_role!r}): rôle inconnu. "
            f"Rôles valides: {sorted(ROLE_MAPPING)}"
        )
    min_level = ROLE_MAPPING.get(min_role, 0)
    settings = get_settings()
    
    async def role_checker(
        user: TokenPayload = Depends(get_current_user)
    ) -> TokenPayload:
        # Vérifier le rôle pour cette application uniquement
        # Note: Les rôles globaux du Hub ne sont pas pris en compte ici
        user_level = user.get_app_role_level(settings.APP_SLUG)
        
        if user_level < min_level:
            role_name = user.get_app_role(settings.APP_SLUG) or "aucun"
            raise HTTPException(
                status_code=status.HTTP_403_FORBIDDEN,
                detail=f"Rôle insuffisant. Requis: {min_role}, Actuel: {role_name}"
            )
        
        return user

    role_checker.__auth_level__ = min_role
    role_checker.__auth_roles__ = (min_role,)
    return role_checker


def require_role_or_service(min_role: str):
    """
    Dépendance pour exiger un rôle minimum OU un service account (M2M).

    Permet aux utilisateurs avec le rôle requis ET aux service accounts
    d'accéder à l'endpoint. Utile pour les endpoints admin qui doivent
    aussi être accessibles par d'autres services via M2M.

    Args:
        min_role: Rôle minimum requis pour les utilisateurs humains

    Raises:
        ValueError: si min_role n'est pas un rôle connu — fail-closed :
            une typo ne doit jamais silencieusement autoriser tout le monde.
    """
    if min_role not in ROLE_MAPPING:
        raise ValueError(
            f"require_role_or_service({min_role!r}): rôle inconnu. "
            f"Rôles valides: {sorted(ROLE_MAPPING)}"
        )
    min_level = ROLE_MAPPING.get(min_role, 0)
    settings = get_settings()

    async def role_or_service_checker(
        user: TokenPayload = Depends(get_current_user)
    ) -> TokenPayload:
        # Service account (M2M) → autorisé sans vérification de rôle app
        if user.is_service_account():
            logger.debug(f"✅ Accès M2M autorisé pour {user.sub}")
            return user

        # Sinon, vérifier le rôle pour cette application uniquement
        user_level = user.get_app_role_level(settings.APP_SLUG)

        if user_level < min_level:
            role_name = user.get_app_role(settings.APP_SLUG) or "aucun"
            raise HTTPException(
                status_code=status.HTTP_403_FORBIDDEN,
                detail=f"Rôle insuffisant. Requis: {min_role}, Actuel: {role_name}"
            )

        return user

    role_or_service_checker.__auth_level__ = min_role
    role_or_service_checker.__auth_roles__ = (min_role,)
    return role_or_service_checker


def require_any_role(*roles: str):
    """
    Décorateur/dépendance pour exiger l'un des rôles spécifiés.
    
    Usage:
        @app.get("/special")
        async def special_endpoint(user: TokenPayload = Depends(require_any_role("admin", "manager"))):
            ...
    """
    settings = get_settings()
    
    async def role_checker(
        user: TokenPayload = Depends(get_current_user)
    ) -> TokenPayload:
        # Vérifier le rôle pour cette application uniquement
        # Note: Les rôles globaux du Hub ne sont pas pris en compte ici
        user_role = user.get_app_role(settings.APP_SLUG)
        
        if user_role not in roles:
            raise HTTPException(
                status_code=status.HTTP_403_FORBIDDEN,
                detail=f"Rôle requis: {' ou '.join(roles)}. Actuel: {user_role or 'aucun'}"
            )
        
        return user

    role_checker.__auth_level__ = max(roles, key=lambda r: ROLE_MAPPING.get(r, 0))
    role_checker.__auth_roles__ = tuple(roles)
    return role_checker


def require_service_account():
    """
    Dépendance pour exiger un service account (M2M).
    Utilisé pour les endpoints inter-services.
    """
    async def service_checker(
        user: TokenPayload = Depends(get_current_user)
    ) -> TokenPayload:
        if not user.is_service_account():
            raise HTTPException(
                status_code=status.HTTP_403_FORBIDDEN,
                detail="Accès réservé aux service accounts"
            )
        return user

    service_checker.__auth_level__ = "service"
    service_checker.__auth_roles__ = ("service",)
    return service_checker


async def authenticate_websocket(
    token: Optional[str], min_role: str = "admin"
) -> TokenPayload:
    """
    Authentifie une connexion WebSocket par token en query param (pas de header
    Authorization sur un WS navigateur — pattern SSE du Hub).

    Même logique que `require_role`, mais avec résolution du singleton `hub_auth`
    À L'APPEL (via `_decode_token_resilient`), pour que le mock conftest
    (`patch('hub_socle.auth.hub_auth')`) s'applique comme pour les routes HTTP.
    Le token n'est jamais loggé (ni ici, ni par les appelants).

    Porté d'exemple-app (dictée WS).

    Args:
        token: Token JWT brut issu du query param (`?token=…`), ou None.
        min_role: Rôle minimum requis sur l'app ("viewer", "user", "manager",
            "admin", "service").

    Returns:
        TokenPayload décodé en cas de succès.

    Raises:
        ValueError: si min_role est inconnu — fail-closed (cf. require_role).
        HTTPException: 401 si token absent/invalide, 403 si rôle insuffisant.
    """
    if min_role not in ROLE_MAPPING:
        raise ValueError(
            f"authenticate_websocket({min_role!r}): rôle inconnu. "
            f"Rôles valides: {sorted(ROLE_MAPPING)}"
        )
    if not token:
        raise HTTPException(
            status_code=status.HTTP_401_UNAUTHORIZED,
            detail="Token d'authentification requis",
        )

    payload = await _decode_token_resilient(token)

    app_settings = get_settings()
    min_level = ROLE_MAPPING[min_role]
    user_level = payload.get_app_role_level(app_settings.APP_SLUG)
    if user_level < min_level:
        role_name = payload.get_app_role(app_settings.APP_SLUG) or "aucun"
        raise HTTPException(
            status_code=status.HTTP_403_FORBIDDEN,
            detail=f"Rôle insuffisant. Requis: {min_role}, Actuel: {role_name}",
        )
    return payload
