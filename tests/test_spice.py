import gzip
from pathlib import Path

import spice_tools

FIXTURE = """RC lowpass
.subckt inv a y vdd vss w=1u
M1 y a vss vss nch w=1u l=0.1u
.model nch nmos level=1
.ends
X1 in out vdd vss inv
.include "models.sp"
.end
"""


def write_netlist(tmp_path: Path) -> Path:
    path = tmp_path / "cell.sp"
    path.write_text(FIXTURE, encoding="utf-8")
    return path


def test_parses_title_subckt_and_nested_model(tmp_path):
    netlist = spice_tools.parse(write_netlist(tmp_path))
    assert netlist.title == "RC lowpass"
    assert netlist.dialect == "hspice"
    assert [subckt.name for subckt in netlist.subckts()] == ["inv"]

    subckt = netlist.subckt("INV")
    assert subckt.ports == ["a", "y", "vdd", "vss"]
    assert [(param.name, param.value) for param in subckt.params] == [("w", "1u")]
    assert [instance.name for instance in subckt.instances()] == ["M1"]
    device = subckt.instances()[0]
    assert device.kind == "M"
    assert device.positional == ["y", "a", "vss", "vss", "nch"]
    assert device.nodes == ["y", "a", "vss", "vss"]
    assert device.model_or_value == "nch"
    assert [(param.name, param.value) for param in device.params] == [
        ("w", "1u"),
        ("l", "0.1u"),
    ]
    assert [directive.name for directive in subckt.directives()] == ["model"]
    assert subckt.directives()[0].args == ["nch", "nmos"]
    assert [
        (param.name, param.value)
        for param in subckt.directives()[0].params
    ] == [("level", "1")]
    assert [statement.name for statement in subckt.statements()] == ["M1", "model"]

    assert [instance.name for instance in netlist.instances()] == ["X1"]
    assert netlist.instances()[0].model_or_value == "inv"
    assert [directive.name for directive in netlist.directives()] == [
        "include",
        "end",
    ]


def test_continuation_keeps_device_and_line(tmp_path):
    path = tmp_path / "cont.sp"
    path.write_text(
        "demo\n.subckt inv a y\nM1 y a 0 0 nch\n+ w=1u\n.ends\n",
        encoding="utf-8",
    )
    netlist = spice_tools.parse(path)
    device = netlist.subckt("inv").instances()[0]
    assert [(param.name, param.value) for param in device.params] == [("w", "1u")]
    assert device.line == 3


def test_control_and_protected_blocks_are_skipped(tmp_path):
    path = tmp_path / "blocks.sp"
    path.write_text(
        ".control\nrun\n.endc\n.protect\nRsecret a b 1k\n.unprotect\nR1 a b 1k\n",
        encoding="utf-8",
    )
    netlist = spice_tools.parse(path)
    assert [instance.name for instance in netlist.instances()] == ["R1"]
    assert [directive.name for directive in netlist.directives()] == [
        "control",
        "endc",
        "protect",
        "unprotect",
    ]


def test_five_terminal_mos_keeps_positional(tmp_path):
    path = tmp_path / "mos.sp"
    path.write_text(
        ".subckt x d g s b t\nM1 d g s b t nch w=1u\n.ends\n",
        encoding="utf-8",
    )
    device = spice_tools.parse(path).subckt("x").instances()[0]
    assert device.positional == ["d", "g", "s", "b", "t", "nch"]
    assert device.nodes == ["d", "g", "s", "b"]


def test_first_line_subckt_has_no_title(tmp_path):
    path = tmp_path / "cdl.sp"
    path.write_text(".subckt inv a y\n.ends\n", encoding="utf-8")
    assert spice_tools.parse(path).title is None


def test_end_stops_the_file(tmp_path):
    path = tmp_path / "end.sp"
    path.write_text("demo\nR1 a b 1k\n.end\nR2 c d 2k\n", encoding="utf-8")
    netlist = spice_tools.parse(path)
    assert [instance.name for instance in netlist.instances()] == ["R1"]


def test_gzip_input(tmp_path):
    path = tmp_path / "cell.sp.gz"
    path.write_bytes(gzip.compress(FIXTURE.encode()))
    assert spice_tools.parse(path).subckt("inv").name == "inv"


def test_cli_subckts_prints_inv(tmp_path):
    from click.testing import CliRunner
    from spice_tools.cli import main

    result = CliRunner().invoke(main, ["subckts", str(write_netlist(tmp_path))])
    assert result.exit_code == 0
    assert "inv" in result.output
    assert "a,y,vdd,vss" in result.output


def test_cli_summary_counts(tmp_path):
    from click.testing import CliRunner
    from spice_tools.cli import main

    result = CliRunner().invoke(main, ["summary", str(write_netlist(tmp_path))])
    assert result.exit_code == 0
    assert "subckts: 1" in result.output


def test_cli_instances_filters_subckt(tmp_path):
    from click.testing import CliRunner
    from spice_tools.cli import main

    result = CliRunner().invoke(
        main, ["instances", str(write_netlist(tmp_path)), "--subckt", "inv"]
    )
    assert result.exit_code == 0
    assert "M1" in result.output
    assert "X1" not in result.output
