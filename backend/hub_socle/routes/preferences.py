# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""
Routes pour les préférences utilisateur.
Chaque utilisateur peut gérer ses propres préférences (thème, langue, etc.).
"""
from fastapi import APIRouter, Depends
from sqlalchemy.ext.asyncio import AsyncSession
from sqlalchemy import select
import logging

from hub_socle.database import get_db
from hub_socle.auth import get_current_user, TokenPayload
from hub_socle.models_core import UserPreference
from hub_socle.schemas_core import UserPreferenceUpdate, UserPreferenceResponse

logger = logging.getLogger(__name__)

router = APIRouter(prefix="/api", tags=["Preferences"])


@router.get("/preferences", response_model=UserPreferenceResponse)
async def get_preferences(
    user: TokenPayload = Depends(get_current_user),
    db: AsyncSession = Depends(get_db)
):
    """Récupère les préférences de l'utilisateur connecté."""
    result = await db.execute(
        select(UserPreference).where(UserPreference.username == user.sub)
    )
    prefs = result.scalar_one_or_none()
    
    if not prefs:
        # Créer des préférences par défaut
        prefs = UserPreference(username=user.sub)
        db.add(prefs)
        await db.flush()
        await db.refresh(prefs)
        # Commit explicite : le lazy-create doit être visible immédiatement
        # (le teardown de get_db commite après l'envoi de la réponse)
        await db.commit()

    return UserPreferenceResponse.model_validate(prefs)


@router.put("/preferences", response_model=UserPreferenceResponse)
async def update_preferences(
    prefs_data: UserPreferenceUpdate,
    user: TokenPayload = Depends(get_current_user),
    db: AsyncSession = Depends(get_db)
):
    """Met à jour les préférences de l'utilisateur connecté."""
    result = await db.execute(
        select(UserPreference).where(UserPreference.username == user.sub)
    )
    prefs = result.scalar_one_or_none()
    
    if not prefs:
        prefs = UserPreference(username=user.sub)
        db.add(prefs)
    
    # Mise à jour des champs fournis
    update_data = prefs_data.model_dump(exclude_unset=True)
    for field, value in update_data.items():
        setattr(prefs, field, value)
    
    await db.flush()
    await db.refresh(prefs)
    # Commit explicite en fin de handler d'écriture : visible immédiatement
    # par les clients qui enchaînent écriture → lecture (le teardown de
    # get_db commite après l'envoi de la réponse)
    await db.commit()

    return UserPreferenceResponse.model_validate(prefs)
