"""The timing-data report runs without DEF for built-in and external readers."""

import csv
import subprocess
import sys
from io import StringIO
from pathlib import Path

import pytest


@pytest.mark.parametrize("backend", ["otd", "synthetic"])
def test_clock_roles_report_reads_supported_sources(
    backend: str, tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    from timing_data import read_clock_data, write_clock_roles_csv

    if backend == "otd":
        source = tmp_path / "design.otd"
        source.write_text(
            "otd 1\nclock main 1 0 0.5\nclock aux 2 0 1\n"
            "n clk c clocks=0,1\nn payload d\ni u_leaf\np CK c clocks=1\nend 2 1 0\n",
            encoding="utf-8",
        )
        spec = str(source)
    else:
        (tmp_path / "synthetic_timing_reader.py").write_text(
            "from timing_data import ClockData\n"
            "def read(path):\n"
            "    net, pin = path.read_text(encoding='utf-8').splitlines()\n"
            "    pin_key = ('u_leaf', pin)\n"
            "    return ClockData('synthetic', path, nets={net: 'c', 'payload': 'd'},\n"
            "                     pins={pin_key: 'c'},\n"
            "                     domains={net: ('main', 'aux'), pin_key: ('aux',)})\n",
            encoding="utf-8",
        )
        metadata = tmp_path / "synthetic_timing_reader-1.0.dist-info"
        metadata.mkdir()
        (metadata / "METADATA").write_text(
            "Name: synthetic-timing-reader\nVersion: 1.0\n", encoding="utf-8",
        )
        (metadata / "entry_points.txt").write_text(
            "[open_eda_file_tools.clock_data]\nsynthetic = synthetic_timing_reader:read\n",
            encoding="utf-8",
        )
        monkeypatch.syspath_prepend(str(tmp_path))
        source = tmp_path / "design.synthetic"
        source.write_text("clk\nCK\n", encoding="utf-8")
        spec = f"synthetic:{source}"

    data = read_clock_data(spec)
    assert data.backend == backend
    assert data.source == source
    report = StringIO()
    write_clock_roles_csv(data, report)
    assert list(csv.reader(StringIO(report.getvalue()))) == [
        ["kind", "instance", "name", "role", "domains"],
        ["net", "", "clk", "c", '["main", "aux"]'],
        ["net", "", "payload", "d", ""],
        ["pin", "u_leaf", "CK", "c", '["aux"]'],
    ]


def test_loading_and_reporting_otd_does_not_import_def(tmp_path: Path) -> None:
    source = tmp_path / "design.otd"
    source.write_text("otd 1\nn clk c\nend 1 0 0\n", encoding="utf-8")

    completed = subprocess.run(
        [
            sys.executable, "-c",
            "import io, sys\n"
            "from timing_data import read_clock_data, write_clock_roles_csv\n"
            "write_clock_roles_csv(read_clock_data(sys.argv[1]), io.StringIO())\n"
            "assert 'def_tools' not in sys.modules\n",
            str(source),
        ],
        cwd=Path(__file__).resolve().parents[1],
        capture_output=True,
        text=True,
        check=False,
    )
    assert completed.returncode == 0, completed.stderr


def test_old_modules_share_public_api_and_backend_registration(tmp_path: Path) -> None:
    import timing_data
    from def_tools import clock_data as legacy_clock_data
    from def_tools import otd as legacy_otd
    from timing_data import otd

    for name in (
        "ClockData", "ClockDataError", "ClockDataBackendError", "ClockDataFormatError",
        "backends", "parse_source", "read_clock_cells", "read_clock_data", "register_backend",
    ):
        assert getattr(legacy_clock_data, name) is getattr(timing_data, name)
    for name in legacy_otd.__all__:
        assert getattr(legacy_otd, name) is getattr(otd, name)

    source = tmp_path / "names"
    source.write_text("u_clock\n", encoding="utf-8")

    def read(path: Path) -> timing_data.ClockData:
        return timing_data.ClockData(
            "unit-shared", path, instances=dict.fromkeys(path.read_text().splitlines(), "c"),
        )

    legacy_clock_data.register_backend("unit-shared", read)
    data = timing_data.read_clock_data(f"unit-shared:{source}")
    assert legacy_clock_data.resolve_clock_instances(data, "unused.def", None).cells == ("u_clock",)
