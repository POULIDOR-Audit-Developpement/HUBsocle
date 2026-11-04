# Contribuer à HUBsocle

Ce dépôt fait partie du stack POULIDOR (AGPL-3.0-or-later). Les conventions
complètes (CLA, licences, style, releases) vivent dans le
[CONTRIBUTING.md du méta-repo POULIDOR](https://github.com/POULIDOR-Audit-Developpement/POULIDOR/blob/main/CONTRIBUTING.md).

1. Fork + branche par chantier (`feat/…`, `fix/…`).
2. Conventional Commits.
3. Toute modification passe la suite de tests : `python -m pytest backend/tests -q`.
4. Bump de `VERSION` + entrée `CHANGELOG.md` à chaque release.
