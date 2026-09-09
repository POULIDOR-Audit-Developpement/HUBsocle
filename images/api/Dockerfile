# Image de base API — socle POULIDOR (contexte de build : racine HUBsocle)
FROM python:3.11-slim AS builder
WORKDIR /build
RUN apt-get update && apt-get install -y gcc libpq-dev && rm -rf /var/lib/apt/lists/*
# backend/ est APLATI dans /build/hub_socle_pkg/ (pyproject.toml à la racine du projet)
COPY backend/ /build/hub_socle_pkg/
# VERSION à ../VERSION relatif au paquet hub_socle (résolution dynamique setuptools attr:)
COPY VERSION /build/VERSION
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
RUN apt-get update && apt-get install -y libpq5 curl && rm -rf /var/lib/apt/lists/*
RUN useradd -m -u 1000 appuser
# Socle : dépendances + paquet hub_socle (installé depuis le checkout local)
COPY --from=builder /build/wheels /tmp/wheels/
RUN pip install --no-cache-dir /tmp/wheels/* && rm -rf /tmp/wheels
# Entrypoint socle : HORS de /app pour ne jamais être masqué par le COPY des apps
COPY backend/hub_socle/entrypoint.sh /usr/local/bin/socle-entrypoint
RUN chmod +x /usr/local/bin/socle-entrypoint && mkdir -p /app/uploads /app/storage \
    && chown -R appuser:appuser /app /usr/local/bin/socle-entrypoint
USER appuser
EXPOSE 8000
ENTRYPOINT ["/usr/local/bin/socle-entrypoint"]
