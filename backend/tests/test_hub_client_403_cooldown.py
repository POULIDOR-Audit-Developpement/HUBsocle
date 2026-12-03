# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""403 « Service account désactivé » au mint M2M : credentials CONSERVÉES,
aucune réinscription, cooldown exponentiel dès le 1er refus.

Deux incidents :

- 09-10/11/2026 : atelier non approuvé → SA désactivé → chaque
  get_m2m_token() faisait 3 réinscriptions + 4 mints (403 systématique),
  et le cycle applicatif suivant (sync ~2 min) repartait de zéro — aucun
  état entre les invocations. Résultat côté hub : 2019 réinscriptions
  legacy + 2523×403 + 257×429 en 2h35.
- 03/12/2026 (labo, Hub strict) : sur un 403 le handler purgeait les
  credentials (os.remove) puis réinscrivait → le Hub répond 401 « Token
  M2M requis pour réinscrire cette application » (le secret, bien que
  valide, n'est plus en mémoire) → boucle infinie. Après approbation
  admin (SA activé SANS rotation du secret) l'app ne peut plus se
  connecter : deadlock, récupération manuelle uniquement.

La règle : un 403 « SA désactivé » (app pending ou SA suspendu) signifie
que le secret est VALIDE mais inactif côté Hub — il ne tourne pas à
l'approbation. On pose donc le cooldown exponentiel 60·2^(n-1) (plafonné
300 s) dès le premier refus, sans aucun appel réseau pendant le cooldown
ni suppression des credentials ; le premier mint 200 lève le cooldown.
Le flag `is_m2m_unavailable` (posé sur 403/401, levé sur 200) alimente la
santé (`hub_connected`) — cf. tests/test_health_m2m_unavailable.py.
"""
import pytest
import httpx
from datetime import datetime, timezone
from unittest.mock import AsyncMock, patch

import hub_socle.hub_client as hub_client_module
from hub_socle.hub_client import hub_client, HubCredentials


def _mk_strict_transport(calls: list, token_statuses: list):
    """Hub STRICT : /api/auth/token déroule `token_statuses` (dernier répété ;
    200 → {"access_token": "tok.ok", "expires_at": "2099-01-01T00:00:00Z"}) ;
    /api/apps/register → 401 "Token M2M requis pour réinscrire cette application"."""
    index = {"next": 0}
    details = {
        403: "Service account désactivé",
        401: "Identifiants service account invalides",
    }

    def handler(request: httpx.Request) -> httpx.Response:
        calls.append(str(request.url.path))
        if request.url.path == "/api/auth/token":
            i = index["next"]
            index["next"] += 1
            status = token_statuses[min(i, len(token_statuses) - 1)]
            if status == 200:
                return httpx.Response(
                    200,
                    content=(b'{"access_token": "tok.ok", '
                             b'"expires_at": "2099-01-01T00:00:00Z"}'),
                    request=request)
            return httpx.Response(
                status,
                content=f'{{"detail": "{details.get(status, "refusé")}"}}'.encode("utf-8"),
                request=request)
        return httpx.Response(
            401,
            content='{"detail": "Token M2M requis pour réinscrire cette application"}'.encode("utf-8"),
            request=request,
        )

    return httpx.MockTransport(handler)


@pytest.fixture
def fresh_client(monkeypatch, tmp_path):
    """Client socle avec credentials posées (token absent), counters nets,
    backoffs neutralisés (on teste la logique, pas les temps réels).
    CREDENTIALS_FILE redirigé vers tmp_path et pré-écrit (3 lignes) : les
    tests vérifient que ce fichier SURVIT au 403 (jamais de purge)."""
    saved = (hub_client._credentials, getattr(hub_client, "_m2m_cooldown_until", None),
             getattr(hub_client, "_m2m_403_strikes", 0),
             getattr(hub_client, "_m2m_unavailable", False))
    monkeypatch.setattr(hub_client_module, "CREDENTIALS_FILE",
                        str(tmp_path / ".hub_credentials"))
    (tmp_path / ".hub_credentials").write_text("sa_incident\nsecret\ntest\n")
    hub_client._m2m_cooldown_until = None
    hub_client._m2m_403_strikes = 0
    hub_client._m2m_unavailable = False
    hub_client._credentials = HubCredentials(
        client_id="sa_incident", client_secret="secret", version="test")
    monkeypatch.setattr(hub_client_module.asyncio, "sleep",
                        AsyncMock(return_value=None))
    yield hub_client
    (hub_client._credentials, hub_client._m2m_cooldown_until,
     hub_client._m2m_403_strikes, hub_client._m2m_unavailable) = saved


def _with_transport(transport):
    client = httpx.AsyncClient(transport=transport)
    return patch.object(hub_client, "_get_client", AsyncMock(return_value=client))


async def test_403_sa_disabled_keeps_credentials_and_never_registers(fresh_client, tmp_path):
    calls: list = []
    with _with_transport(_mk_strict_transport(calls, [403])):
        assert await hub_client.get_m2m_token() is None
    assert "/api/apps/register" not in calls, "403 SA désactivé : aucune réinscription (401 jeton absent sur Hub strict)"
    assert calls.count("/api/auth/token") == 1, "un seul mint par cycle"
    assert hub_client._credentials is not None and hub_client._credentials.client_id == "sa_incident"
    assert (tmp_path / ".hub_credentials").exists(), "le fichier .hub_credentials doit être conservé"
    assert hub_client._m2m_cooldown_until is not None
    assert hub_client._m2m_403_strikes == 1
    assert hub_client.is_m2m_unavailable is True

async def test_403_cooldown_blocks_network_then_recovers_after_approval(fresh_client, tmp_path):
    calls: list = []
    with _with_transport(_mk_strict_transport(calls, [403, 200])):
        assert await hub_client.get_m2m_token() is None          # app pending : 403, strike 1
        assert await hub_client.get_m2m_token() is None          # cooldown : zéro réseau
        assert calls == ["/api/auth/token"]
        fresh_client._m2m_cooldown_until = None                  # le temps passe, l'admin a approuvé
        token = await hub_client.get_m2m_token()
    assert token == "tok.ok"
    assert calls == ["/api/auth/token", "/api/auth/token"]
    assert hub_client._m2m_cooldown_until is None and hub_client._m2m_403_strikes == 0
    assert hub_client.is_m2m_unavailable is False
    assert (tmp_path / ".hub_credentials").exists()

async def test_401_invalid_secret_flags_m2m_unavailable(fresh_client):
    calls: list = []
    with _with_transport(_mk_strict_transport(calls, [401])):
        assert await hub_client.get_m2m_token() is None
    assert hub_client.is_m2m_unavailable is True


@pytest.mark.asyncio
@pytest.mark.timeout(30)
async def test_403_cooldown_caps_at_300s(fresh_client):
    """App en attente des heures : le plafond du cooldown garantit un
    rétablissement ≤ 300 s après une approbation différée."""
    calls: list = []
    durations: list = []
    with _with_transport(_mk_strict_transport(calls, [403])):
        for _ in range(8):
            assert await hub_client.get_m2m_token() is None
            durations.append((hub_client._m2m_cooldown_until - datetime.now(timezone.utc)).total_seconds())
            hub_client._m2m_cooldown_until = None   # le temps passe : cycle suivant
    assert durations[:3] == pytest.approx([60, 120, 240], abs=1), durations
    assert all(d <= 300.5 for d in durations), durations
    assert durations[-1] >= 299, durations
