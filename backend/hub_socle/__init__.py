"""Socle applicatif POULIDOR."""
from pathlib import Path

__version__ = Path(__file__).parent.parent.parent.joinpath("VERSION").read_text().strip() \
    if Path(__file__).parent.parent.parent.joinpath("VERSION").exists() else "2.22.0"

from hub_socle.app import create_app  # noqa: E402
