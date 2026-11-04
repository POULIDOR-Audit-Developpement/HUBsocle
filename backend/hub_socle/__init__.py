# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""Socle applicatif POULIDOR."""
from hub_socle.__version import __version__

from hub_socle.app import create_app, register_settings_extra  # noqa: E402
from hub_socle.routes.backup import register_backup_extra_files  # noqa: E402
