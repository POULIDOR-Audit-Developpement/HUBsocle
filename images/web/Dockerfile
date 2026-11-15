# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

# Image de base web nginx — socle POULIDOR (contexte : images/web)
FROM nginx:alpine
ARG SOCLE_VERSION=0.0.0
LABEL org.opencontainers.image.title="poulidor/socle-web"
LABEL org.opencontainers.image.version="${SOCLE_VERSION}"
RUN apk add --no-cache openssl && mkdir -p /etc/nginx/ssl
COPY nginx/nginx.conf /etc/nginx/conf.d/default.conf
COPY nginx/nginx-ssl.conf /etc/nginx/nginx-ssl.conf.template
# Snippet headers sécurité — dans templates/ (PAS conf.d/ : auto-inclusion
# http sinon), inclus explicitement par les confs server + locations.
COPY nginx/security-headers.conf /etc/nginx/templates/security-headers.conf
# Durcissement non-root (pattern HUB_base, audit #21) — ssl inclus pour la
# génération de certificats par l'entrypoint non-root
RUN chown -R nginx:nginx /var/cache/nginx /var/log/nginx /etc/nginx/conf.d /etc/nginx/ssl \
    && touch /var/run/nginx.pid && chown nginx:nginx /var/run/nginx.pid
# L'entrypoint SSL de l'app (génération de certs) est monté/copié par l'app :
# il appelle nginx en PID 1. Le socle fournit l'entrypoint par défaut :
COPY entrypoint-web.sh /usr/local/bin/socle-entrypoint-web
RUN chmod +x /usr/local/bin/socle-entrypoint-web
USER nginx
EXPOSE 80 443
ENTRYPOINT ["/usr/local/bin/socle-entrypoint-web"]
