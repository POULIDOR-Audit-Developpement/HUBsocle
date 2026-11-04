# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""sync-from-hub : le body envoyé au Hub doit être du JSON.

Bug trouvé par l'app canari (E2E banc 2026-10-31) : le socle envoyait
`data={"clear_existing": ...}` (form) — la route Hub
`POST /api/apps/{slug}/backup/{backup_id}/restore` attend un JSON body
(`options: RestoreToAppRequest`) et répondait 422 « Input should be a valid
dictionary or object to extract fields from ».
"""
import pytest
from hub_socle.config import get_settings


@pytest.mark.asyncio
async def test_sync_from_hub_sends_json_body(admin_client, monkeypatch):
    """Le restore demandé au Hub utilise `json=`, jamais `data=` (form)."""
    calls = []

    async def fake_call(endpoint=None, method=None, **kw):
        calls.append((endpoint, method, kw))
        if "backup/latest" in (endpoint or ""):
            return {"backup_id": "bk-1", "app_slug": get_settings().APP_SLUG}
        return {"success": True, "total_tables": 1, "total_imported": 1,
                "tables_restored": {}, "files_restored": 0}

    monkeypatch.setattr("hub_socle.routes.backup.hub_client.call_hub_endpoint",
                        fake_call)
    from types import SimpleNamespace
    monkeypatch.setattr(
        "hub_socle.routes.backup.hub_client._credentials",
        SimpleNamespace(access_token="tok", version="1.0.0"), raising=False)

    response = await admin_client.post("/api/admin/sync-from-hub",
                                       json={"backup_id": "bk-1"})
    assert response.status_code == 200, response.text[:300]

    restore_calls = [c for c in calls if "/restore" in (c[0] or "")]
    assert restore_calls, f"appel restore absent: {calls}"
    endpoint, method, kw = restore_calls[0]
    assert method == "POST"
    assert "data" not in kw, "form envoyé — le Hub attend un JSON body"
    assert kw.get("json") == {"clear_existing": False}
