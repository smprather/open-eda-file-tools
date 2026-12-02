"""Clock/data roles and reader discovery for timing-data sources.

A *backend* reads one source file and supplies the role for each net, pin
or instance it describes: ``c`` clock network, ``d`` data, ``u`` unconstrained,
``z`` never switches. It can also supply clock domain names.

Built-in backends:

``otd``    OTD, this project's open timing-data format (``docs/otd.md``).
``names``  A plain list of clock-tree instance names (``--clock-cells``).

Other backends (a vendor ``twf`` reader, for example) live outside this
project and plug in by name, through any of:

* the ``open_eda_file_tools.clock_data`` entry-point group of an installed
  package (``name = "package.module:reader"``);
* the ``OPEN_EDA_CLOCK_DATA_BACKENDS`` environment variable, a comma-separated
  list of ``name=package.module:reader``, for builds without package metadata;
* ``register_backend(name, reader)`` from Python.

A backend that is not installed is an error, never an empty answer.
"""

from __future__ import annotations

import importlib
import json
import os
import re
from collections.abc import Callable, Mapping
from dataclasses import dataclass, field
from importlib.metadata import entry_points
from pathlib import Path

from liberty_tools._text_input import open_text

ROLES = ("c", "d", "u", "z")
CLOCK_ROLE = "c"
ENTRY_POINT_GROUP = "open_eda_file_tools.clock_data"
BACKENDS_ENV = "OPEN_EDA_CLOCK_DATA_BACKENDS"

EXIT_BACKEND_MISSING = 3
EXIT_SOURCE_MALFORMED = 4

PinKey = tuple[str, str]
ObjectKey = str | PinKey


class ClockDataError(Exception):
    """A clock-data source could not be turned into an answer."""

    exit_code = 1


class ClockDataBackendError(ClockDataError):
    """No backend is available for the requested source."""

    exit_code = EXIT_BACKEND_MISSING


class ClockDataFormatError(ClockDataError):
    """The backend ran, but the source is malformed or carries no answer."""

    exit_code = EXIT_SOURCE_MALFORMED


@dataclass(frozen=True)
class ClockData:
    """What a backend returns: a role for every object the source describes.

    An object appears once, with one role. A backend whose source holds
    several records per object must apply the precedence rule itself: any
    clock record makes the object ``c``.

    ``pins`` is keyed by ``(instance, pin)``; instance ``"-"`` is a top-level
    port. Consumers that join this data to other sources need matching names.

    ``domains`` is optional: the names of the clocks reaching an object, keyed
    by net name, pin key or instance name. A backend that does not know leaves
    the object out.
    """

    backend: str
    source: Path
    nets: Mapping[str, str] = field(default_factory=dict)
    pins: Mapping[PinKey, str] = field(default_factory=dict)
    instances: Mapping[str, str] = field(default_factory=dict)
    domains: Mapping[ObjectKey, tuple[str, ...]] = field(default_factory=dict)

    def clock_nets(self) -> list[str]:
        return [name for name, role in self.nets.items() if role == CLOCK_ROLE]

    def clock_pins(self) -> list[PinKey]:
        return [key for key, role in self.pins.items() if role == CLOCK_ROLE]

    def clock_instances(self) -> list[str]:
        return [name for name, role in self.instances.items() if role == CLOCK_ROLE]


Backend = Callable[[Path], ClockData]


def read_clock_cells(path: Path) -> set[str]:
    """Read clock-tree instance names: a JSON list or one name per line."""
    with open_text(path) as (source, _):
        text = source.read()
    stripped = text.lstrip()
    if stripped.startswith("["):
        return {str(value) for value in json.loads(stripped)}
    return {
        line.strip()
        for line in text.splitlines()
        if line.strip() and not line.lstrip().startswith("#")
    }


def _names_backend(path: Path) -> ClockData:
    names = read_clock_cells(path)
    return ClockData("names", path, instances=dict.fromkeys(sorted(names), CLOCK_ROLE))


def _otd_backend(path: Path) -> ClockData:
    from .otd import read_otd

    parsed = read_otd(path)
    domains = {key: parsed.domain_names(key) for key in parsed.domains}
    return ClockData("otd", path, nets=parsed.nets, pins=parsed.pins, domains=domains)


_BUILTIN: dict[str, Backend] = {"names": _names_backend, "otd": _otd_backend}
_REGISTERED: dict[str, Backend] = {}
_SUFFIX_BACKENDS = (
    (".otd", "otd"),
    (".otd.gz", "otd"),
    (".twf", "twf"),
    (".twf.gz", "twf"),
)
_BACKEND_NAME = re.compile(r"[A-Za-z][A-Za-z0-9_-]+")


def register_backend(name: str, reader: Backend) -> None:
    """Register ``reader`` as backend ``name`` for this process.

    Built-in names cannot be replaced: two readers answering to one name
    would silently disagree.
    """
    if not _BACKEND_NAME.fullmatch(name):
        raise ValueError(f"invalid backend name: {name!r}")
    if name in _BUILTIN:
        raise ValueError(f"backend {name!r} is built in and cannot be replaced")
    _REGISTERED[name] = reader


def _entry_point_backends() -> dict[str, Backend]:
    found: dict[str, Backend] = {}
    for entry in entry_points(group=ENTRY_POINT_GROUP):
        if entry.name not in _BUILTIN:
            found[entry.name] = entry.load()
    return found


def _environment_backends() -> dict[str, Backend]:
    found: dict[str, Backend] = {}
    for item in os.environ.get(BACKENDS_ENV, "").split(","):
        item = item.strip()
        if not item:
            continue
        name, _, target = item.partition("=")
        module_name, _, attribute = target.partition(":")
        if not (_BACKEND_NAME.fullmatch(name) and module_name and attribute):
            raise ClockDataBackendError(
                f"{BACKENDS_ENV}: expected name=package.module:reader, got {item!r}"
            )
        if name in _BUILTIN:
            continue
        try:
            found[name] = getattr(importlib.import_module(module_name), attribute)
        except (ImportError, AttributeError) as exc:
            raise ClockDataBackendError(
                f"{BACKENDS_ENV}: cannot load backend `{name}` from {target}: {exc}"
            ) from exc
    return found


def backends() -> dict[str, Backend]:
    """Every available backend.

    Later sources win: entry points, the environment variable,
    ``register_backend``, then the built-ins (which nothing can replace).
    """
    return {
        **_entry_point_backends(),
        **_environment_backends(),
        **_REGISTERED,
        **_BUILTIN,
    }


def parse_source(spec: str | Path) -> tuple[str, Path]:
    """Split ``[BACKEND:]PATH``; without a prefix the suffix picks the backend."""
    text = str(spec)
    prefix, separator, rest = text.partition(":")
    if separator and rest and _BACKEND_NAME.fullmatch(prefix) and not Path(text).exists():
        return prefix, Path(rest)
    lowered = text.lower()
    for suffix, backend in _SUFFIX_BACKENDS:
        if lowered.endswith(suffix):
            return backend, Path(text)
    raise ClockDataBackendError(
        f"--clock-data {text}: cannot tell the backend from the file name; "
        f"write it as BACKEND:PATH (available: {', '.join(sorted(backends()))})"
    )


def read_clock_data(spec: str | Path) -> ClockData:
    """Read a ``[BACKEND:]PATH`` source through its backend.

    Raises ``ClockDataBackendError`` when the backend is not installed and
    ``ClockDataFormatError`` when the source is malformed or describes no
    object; an unreadable file raises ``OSError``.
    """
    name, path = parse_source(spec)
    available = backends()
    reader = available.get(name)
    if reader is None:
        hint = (
            " Vendor TWF dialects are proprietary and are not read by this project: "
            "convert the file to OTD (docs/otd.md) or install a package that provides "
            f"a `twf` backend (`{ENTRY_POINT_GROUP}` entry point or {BACKENDS_ENV})."
            if name == "twf"
            else ""
        )
        raise ClockDataBackendError(
            f"--clock-data {name}:{path}: no `{name}` clock-data backend is installed "
            f"(available: {', '.join(sorted(available))}).{hint}"
        )
    try:
        data = reader(path)
    except ClockDataError:
        raise
    except ValueError as exc:
        raise ClockDataFormatError(str(exc)) from exc
    for kind, objects in (("net", data.nets), ("pin", data.pins), ("instance", data.instances)):
        for key, role in objects.items():
            if role not in ROLES:
                raise ClockDataFormatError(
                    f"{path}: backend `{name}` gave {kind} {key!r} the role {role!r}; "
                    f"roles are {', '.join(ROLES)}"
                )
    if not (data.nets or data.pins or data.instances) and name != "names":
        raise ClockDataFormatError(
            f"{path}: the source describes no net, pin or instance, so nothing can be "
            "classified"
        )
    return data
