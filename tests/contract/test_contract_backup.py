# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)
"""Contrat backup — estimate / create / download / restore round-trip /
list / delete (routes /api/admin/*, gated require_role('admin')).

Shapes pinnées depuis hub_socle/routes/backup.py (réponses Python) et
rust/hub-client/src/backup.rs — le round-trip complet est exécuté en UN
test ordonné (le ZIP du restore est celui créé juste avant).
"""

from __future__ import annotations

import re

ESTIMATE_KEYS = {
    "tables",
    "total_tables",
    "total_rows",
    "total_files",
    "extra_files",
    "database_size_bytes",
    "files_size_bytes",
    "total_size_bytes",
    "total_size_human",
    "estimated_duration_seconds",
    "estimated_duration_human",
    "files_by_category",
    "files_by_mime_type",
    "warning",
}


def test_estimate_shape_14_cles(admin_client):
    response = admin_client.get("/api/admin/backup/estimate")
    assert response.status_code == 200
    body = response.json()
    assert set(body.keys()) == ESTIMATE_KEYS, "14 clés exactes (dont warning)"
    assert isinstance(body["tables"], dict) and body["tables"]
    assert isinstance(body["total_tables"], int) and body["total_tables"] >= 1
    assert isinstance(body["total_rows"], int) and body["total_rows"] >= 0
    assert body["total_size_bytes"] >= 0
    assert isinstance(body["total_size_human"], str) and body["total_size_human"]
    assert isinstance(body["estimated_duration_seconds"], (int, float))
    assert isinstance(body["files_by_category"], dict)
    assert isinstance(body["files_by_mime_type"], dict)
    assert body["warning"] is None or isinstance(body["warning"], str)


def test_backup_gates_401_403(anon_client, user_client):
    response = anon_client.get("/api/admin/backup/estimate")
    assert response.status_code == 401
    assert response.json() == {"detail": "Token d'authentification requis"}
    response = user_client.post("/api/admin/backup")
    assert response.status_code == 403
    assert response.json() == {
        "detail": "Rôle insuffisant. Requis: admin, Actuel: aucun"
    }


def test_backup_flow_round_trip(admin_client):
    """estimate → POST backup (checksum + format_version "3.0") → download
    (ZIP non vide) → restore round-trip (upsert) → list → delete."""
    # --- POST /api/admin/backup ------------------------------------------
    created = admin_client.post("/api/admin/backup")
    assert created.status_code == 200, created.text
    body = created.json()
    assert body["success"] is True
    assert isinstance(body["message"], str) and body["message"]
    metadata = body["metadata"]
    assert metadata["format_version"] == "3.0", "format de backup socle"
    checksum = metadata["checksum"]
    assert re.fullmatch(r"[0-9a-f]{64}", checksum), "SHA-256 hex lowercase"
    backup_id = metadata["backup_id"]
    assert isinstance(backup_id, str) and backup_id
    assert metadata["app_slug"]
    assert isinstance(metadata["table_stats"], dict)
    assert metadata["total_tables"] >= 1
    assert body["download_url"] == (
        f"/api/admin/backup/download?backup_id={backup_id}"
    )

    # --- GET /api/admin/backup/download ----------------------------------
    downloaded = admin_client.get(
        "/api/admin/backup/download", params={"backup_id": backup_id}
    )
    assert downloaded.status_code == 200
    assert downloaded.headers["content-type"].startswith("application/zip")
    assert "attachment" in downloaded.headers.get("content-disposition", "")
    payload = downloaded.content
    assert len(payload) > 0, "ZIP non vide"
    assert payload[:2] == b"PK", "signature ZIP"

    # --- GET /api/admin/backup/list ---------------------------------------
    listing = admin_client.get("/api/admin/backup/list")
    assert listing.status_code == 200
    entries = listing.json()
    assert isinstance(entries, list)
    match = [e for e in entries if e.get("backup_id") == backup_id]
    assert len(match) == 1, f"backup {backup_id} listé une fois"
    assert match[0].get("checksum") == checksum, "checksum cohérent list/backup"

    # --- POST /api/admin/restore (round-trip upsert du MÊME ZIP) ----------
    restored = admin_client.post(
        "/api/admin/restore",
        files={"file": (f"backup_{backup_id}.zip", payload, "application/zip")},
        data={"clear_existing": "false"},
    )
    assert restored.status_code == 200, restored.text
    restore_body = restored.json()
    assert restore_body["success"] is True, restore_body
    assert restore_body["format_version"] == "3.0"
    assert isinstance(restore_body["tables_restored"], dict)
    assert restore_body["total_tables"] >= 1
    assert restore_body["total_imported"] >= 0
    assert restore_body["total_updated"] >= 0
    assert restore_body["total_skipped"] >= 0
    assert restore_body["errors"] == [], f"round-trip sans erreur : {restore_body}"

    # L'app reste servie après restore.
    health = admin_client.get("/api/health")
    assert health.status_code == 200

    # --- DELETE /api/admin/backup/{backup_id} ------------------------------
    deleted = admin_client.delete(f"/api/admin/backup/{backup_id}")
    assert deleted.status_code == 200
    assert deleted.json()["message"] == "Backup supprimé"

    listing = admin_client.get("/api/admin/backup/list")
    assert all(e.get("backup_id") != backup_id for e in listing.json())
    gone = admin_client.get(
        "/api/admin/backup/download", params={"backup_id": backup_id}
    )
    assert gone.status_code == 404
    assert gone.json() == {"detail": "Backup non trouvé"}


def test_download_inconnu_404(admin_client):
    response = admin_client.get(
        "/api/admin/backup/download",
        params={"backup_id": "00000000-0000-0000-0000-000000000000"},
    )
    assert response.status_code == 404
    assert response.json() == {"detail": "Backup non trouvé"}
