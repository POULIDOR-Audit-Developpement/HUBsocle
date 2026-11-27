# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

# Image de base API — socle POULIDOR (contexte de build : racine HUBsocle)
FROM python:3.11-slim AS builder
WORKDIR /build
# Sans frontend non interactif, chaque `apt-get install` du build émet des lignes
# « debconf: unable to initialize frontend » — l'export DEBIAN_FRONTEND du script
# d'installation n'entre pas dans docker build (convention HUB_base/hub/Dockerfile).
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y gcc libpq-dev && rm -rf /var/lib/apt/lists/*
# backend/ est APLATI dans /build/hub_socle_pkg/ (pyproject.toml à la racine du projet)
COPY backend/ /build/hub_socle_pkg/
# VERSION à ../VERSION relatif au paquet hub_socle (résolution dynamique setuptools attr:)
COPY VERSION /build/VERSION
# Liste des deps de l'extra datagen (stack data — voir pyproject optional-dependencies),
# extraite par tomllib pour zéro dérive avec le pyproject ; consommée par la stage finale.
RUN python -c "import tomllib;d=tomllib.load(open('/build/hub_socle_pkg/pyproject.toml','rb'))['project'];print(' '.join(d.get('optional-dependencies',{}).get('datagen',[])))" > /build/datagen_deps.txt
# attr: __version__ n'est pas un littéral statique : setuptools IMPORTE hub_socle
# (from hub_socle.app import create_app) → deps runtime requises dans l'env de build.
# On les parse du pyproject (tomllib, zéro dérive) puis wheel sans isolation.
RUN pip install --no-cache-dir "setuptools>=68" \
      $(python -c "import tomllib;print(' '.join(tomllib.load(open('/build/hub_socle_pkg/pyproject.toml','rb'))['project']['dependencies']))") \
 && pip wheel --no-cache-dir --no-build-isolation --wheel-dir /build/wheels /build/hub_socle_pkg

FROM python:3.11-slim
ARG SOCLE_VERSION=0.0.0
LABEL org.opencontainers.image.title="poulidor/socle-api"
LABEL org.opencontainers.image.version="${SOCLE_VERSION}"
WORKDIR /app
# Même convention que la stage builder : l'ENV n'est pas persistante entre
# stages, chaque `apt-get install` émettrait sinon des lignes « debconf:
# unable to initialize frontend » (cf. HUB_base/hub/Dockerfile).
ENV DEBIAN_FRONTEND=noninteractive
# gosu : auto-réparation des volumes root (opt-in) — l'entrypoint socle
# gère le démarrage root (chown volumes → drop appuser) pour les apps qui
# optent via compose (user: "0" + cap_add CHOWN/SETUID/SETGID) ; inutilisé
# en mode par défaut.
RUN apt-get update && apt-get install -y libpq5 curl gosu \
      # Weasyprint (reçus PDF d'exemple-app) : libs système Pango/Cairo + polices
      && apt-get install -y --no-install-recommends \
           libpango-1.0-0 libpangoft2-1.0-0 libharfbuzz0b libcairo2 \
           libgdk-pixbuf-2.0-0 fontconfig fonts-dejavu-core \
      && rm -rf /var/lib/apt/lists/*
RUN useradd -m -u 1000 appuser
# Socle : dépendances + paquet hub_socle (installé depuis le checkout local)
COPY --from=builder /build/wheels /tmp/wheels/
RUN pip install --no-cache-dir /tmp/wheels/* && rm -rf /tmp/wheels
# Brique datagen (extra [datagen] du pyproject) : stack data des apps qui en
# ont besoin (app-exemple-d — masking/synthesis/profiler). Offline-first : les
# apps fines ne peuvent pas pip installer au build, donc le socle embarque.
COPY --from=builder /build/datagen_deps.txt /tmp/datagen_deps.txt
RUN pip install --no-cache-dir $(cat /tmp/datagen_deps.txt) && rm /tmp/datagen_deps.txt
# Entrypoint socle : HORS de /app pour ne jamais être masqué par le COPY des apps
COPY backend/hub_socle/entrypoint.sh /usr/local/bin/socle-entrypoint
RUN chmod +x /usr/local/bin/socle-entrypoint && mkdir -p /app/uploads /app/storage \
    && chown -R appuser:appuser /app /usr/local/bin/socle-entrypoint
# USER appuser CONSERVÉ par défaut : rétrocompatibilité totale avec les apps
# existantes (durcissement strict, jamais root). L'auto-réparation des volumes
# root est un opt-in par app : user: "0" + cap_add CHOWN/SETUID/SETGID.
USER appuser
EXPOSE 8000
ENTRYPOINT ["/usr/local/bin/socle-entrypoint"]
