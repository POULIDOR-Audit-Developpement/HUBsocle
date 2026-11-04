# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

"""Registre de services socle surchargeables (ex. storage custom d'app)."""
from typing import Any, Callable

_services: dict[str, Any] = {}


def register_service(name: str, impl: Any) -> None:
    _services[name] = impl


def get_service(name: str, default: Any = None) -> Any:
    return _services.get(name, default)
