#!/bin/bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

# =============================================================================
# Entrypoint Backend - Auto-détection IP et démarrage
# =============================================================================

set -e

# Couleurs pour les logs
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
NC='\033[0m' # No Color

# === Réparation propriété des volumes de données (root uniquement, opt-in) ===
# Mode par défaut de l'image : USER appuser (durcissement strict, ce bloc est
# court-circuité). Une app qui veut l'auto-réparation démarre le conteneur en
# root avec les caps minimales (compose : user: "0" + cap_add CHOWN,SETUID,SETGID).
# L'entrypoint corrige alors la propriété des répertoires de données montés en
# volume (volumes créés par root : ancien conteneur root, exécution sudo sur
# l'hôte → l'app non-root ne peut plus rien écrire — "Permission denied",
# "attempt to write a readonly database") puis ABANDONNE les privilèges via
# gosu avant de lancer l'application. Un simple redémarrage répare.
if [ "$(id -u)" = "0" ]; then
    for d in /app/storage /app/uploads /app/data /app/certs /app/DATA; do
        if [ -d "$d" ] && [ "$(stat -c %u "$d")" != "1000" ]; then
            echo -e "${YELLOW}🔧 Propriété de $d corrigée (root → appuser)...${NC}"
            chown -R 1000:1000 "$d" 2>/dev/null \
                || echo -e "${YELLOW}⚠️  chown $d impossible (volume read-only ?)${NC}"
        fi
    done
    # Abandon des privilèges : re-exec de cet entrypoint en appuser.
    # Fail-fast : si gosu échoue (caps SETUID/SETGID absentes du compose),
    # on REFUSE de continuer en root — sécurité dégradée = crash explicite.
    if ! gosu appuser:appuser true 2>/dev/null; then
        echo -e "${YELLOW}❌ Exécution root impossible à déléguer à appuser : " \
                "ajoutez cap_add CHOWN/SETUID/SETGID au service (ou retirez " \
                "user: root pour revenir au mode durci).${NC}" >&2
        exit 1
    fi
    exec gosu appuser:appuser /usr/local/bin/socle-entrypoint "$@"
fi

# === Auto-détection de l'IP de l'hôte ===
# Si APP_HOST n'est pas défini, on détecte automatiquement l'IP
if [ -z "$APP_HOST" ]; then
    # Méthode 1 : Via la route par défaut (IP de sortie)
    DETECTED_IP=$(ip route get 8.8.8.8 2>/dev/null | grep -oP 'src \K\S+' || true)
    
    # Méthode 2 : Si l'IP est une IP Docker interne (172.x ou réseau bridge custom),
    # utiliser HUB_HOST car l'app est sur le même serveur
    # On compare avec la gateway Docker pour détecter une IP de conteneur
    DOCKER_GATEWAY=$(ip route 2>/dev/null | grep default | awk '{print $3}' || true)
    IS_DOCKER_IP=false
    if [ -z "$DETECTED_IP" ] || [[ "$DETECTED_IP" == 172.* ]]; then
        IS_DOCKER_IP=true
    elif [ -n "$DOCKER_GATEWAY" ] && [ -n "$DETECTED_IP" ]; then
        # Si l'IP détectée est sur le même sous-réseau que la gateway Docker, c'est une IP conteneur
        DETECTED_PREFIX=$(echo "$DETECTED_IP" | cut -d. -f1-3)
        GATEWAY_PREFIX=$(echo "$DOCKER_GATEWAY" | cut -d. -f1-3)
        if [ "$DETECTED_PREFIX" = "$GATEWAY_PREFIX" ]; then
            IS_DOCKER_IP=true
        fi
    fi

    if [ "$IS_DOCKER_IP" = true ] && [ -n "$HUB_HOST" ]; then
        export APP_HOST="$HUB_HOST"
        echo -e "${GREEN}🌐 APP_HOST auto-détecté (même serveur que Hub): $APP_HOST${NC}"
    elif [ -n "$DETECTED_IP" ]; then
        export APP_HOST="$DETECTED_IP"
        echo -e "${GREEN}🌐 APP_HOST auto-détecté: $APP_HOST${NC}"
    fi
fi

# === Démarrage de l'application ===
echo -e "${GREEN}🚀 Démarrage de l'API (HTTP)...${NC}"
exec uvicorn main:app --host 0.0.0.0 --port 8000 "$@"
