"""Waveform file readers: signal values against time or frequency.

Starts with nutmeg, the ngspice raw output format. A parsed file
holds every plot in order; each plot holds variables, and each
variable is an analog series with measurements: ``value_at`` for
the interpolated value at an axis position, and ``through`` for
the first threshold crossing in a direction inside a window.

``through`` raises :class:`NoEventError` when no event exists in
the window. ``through_all`` returns an empty list for the same
question. Other measurement failures raise ``ValueError``.
"""

from __future__ import annotations

from os import PathLike

from liberty_tools._native import NoEventError
from liberty_tools._native import NutmegFile
from liberty_tools._native import NutmegPlot
from liberty_tools._native import NutmegSeries
from liberty_tools._native import NutmegVariable
from liberty_tools._native import parse_nutmeg

from .version import get_version

__version__ = get_version()

_StrPath = str | PathLike[str]

__all__ = [
    "NutmegFile",
    "NutmegPlot",
    "NutmegSeries",
    "NutmegVariable",
    "NoEventError",
    "parse",
]


def parse(path: _StrPath) -> NutmegFile:
    """Parse a nutmeg (ngspice raw) file into plots and series.

    Unreadable files raise ``OSError``. Malformed files raise
    ``ValueError`` naming the plot and location.
    """
    return parse_nutmeg(path)
