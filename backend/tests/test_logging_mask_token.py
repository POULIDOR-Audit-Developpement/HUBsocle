# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""
Tests de `MaskTokenQueryParamFilter` (porté d'exemple-app) : la dictée vocale
authentifie sa WebSocket par JWT en query param (pas d'en-têtes sur un WS
navigateur) — uvicorn logge l'URL complète, le jeton finirait en clair dans
les logs conteneur. Le filtre masque `token=<valeur>` → `token=***`.
"""
import logging

from hub_socle.logging_config import MaskTokenQueryParamFilter, setup_logging


def _record(msg: str) -> logging.LogRecord:
    return logging.LogRecord(
        name="uvicorn.access", level=logging.INFO, pathname="p", lineno=1,
        msg=msg, args=(), exc_info=None,
    )


def test_mask_token_query_param_in_record():
    f = MaskTokenQueryParamFilter()
    record = _record('GET /api/dictation/ws?token=abc123 HTTP/1.1')

    assert f.filter(record) is True
    assert record.getMessage() == 'GET /api/dictation/ws?token=*** HTTP/1.1'


def test_mask_token_multiple_occurrences_and_delimiters():
    f = MaskTokenQueryParamFilter()
    record = _record("GET /ws?x=1&token=AAA&y=2 HTTP/1.1")

    assert f.filter(record) is True
    assert record.getMessage() == "GET /ws?x=1&token=***&y=2 HTTP/1.1"

    record2 = _record("GET /ws?token=AAA&token=BBB HTTP/1.1")
    assert f.filter(record2) is True
    assert record2.getMessage() == "GET /ws?token=***&token=*** HTTP/1.1"


def test_mask_case_insensitive_and_quoted_url():
    f = MaskTokenQueryParamFilter()
    record = _record('GET /api/dictation/ws?Token=abc HTTP/1.1"')

    assert f.filter(record) is True
    assert record.getMessage() == 'GET /api/dictation/ws?Token=*** HTTP/1.1"'


def test_record_without_token_unchanged():
    f = MaskTokenQueryParamFilter()
    record = _record("GET /api/health 200 OK")

    assert f.filter(record) is True
    assert record.getMessage() == "GET /api/health 200 OK"


def test_setup_logging_attaches_filter_to_uvicorn_loggers():
    setup_logging()
    for name in ("uvicorn", "uvicorn.error", "uvicorn.access"):
        lg = logging.getLogger(name)
        assert any(isinstance(f, MaskTokenQueryParamFilter) for f in lg.filters), name


def test_setup_logging_idempotent_single_mask_filter():
    setup_logging()
    setup_logging()
    for name in ("uvicorn", "uvicorn.error", "uvicorn.access"):
        lg = logging.getLogger(name)
        count = sum(1 for f in lg.filters if isinstance(f, MaskTokenQueryParamFilter))
        assert count == 1, name
