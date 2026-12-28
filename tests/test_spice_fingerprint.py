from __future__ import annotations

import gzip
import json
import os
from typing import Any
from pathlib import Path

import pytest
from click.testing import CliRunner

import spice_tools as spice
from spice_tools.cli import main


def put(path: Path, text: str) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text)
    return path


def names(data):
    return {Path(item["path"]).name for item in data["files"]}


def test_whole_stack_and_opaque_vector(tmp_path):
    deck = put(
        tmp_path / "top.scs",
        """simulator lang=spectre
include "sub/driver.scs"
include "sub/driver.scs" // repeated
vec_include "wave.vec"
""",
    )
    put(
        tmp_path / "sub/driver.scs",
        """subckt Driver (a y)
include "../model.scs"
ends Driver
""",
    )
    model = put(tmp_path / "model.scs", "model nch mos1 type=n\n")
    vec = tmp_path / "wave.vec"
    vec.write_bytes(b'\x00\xff\ninclude "should never open.scs"\n')
    manifest = spice.fingerprint_manifest(deck)
    assert manifest["fingerprint"] == spice.fingerprint(deck)
    assert len(manifest["files"]) == 4
    assert names(manifest) == {"top.scs", "driver.scs", "model.scs", "wave.vec"}
    assert manifest["references"][-1]["kind"] == "leaf"
    assert manifest["files"][0]["digest"].startswith("blake3:")
    assert (
        next(f for f in manifest["files"] if f["path"] == str(deck))["digest"]
        == spice.parse(deck).digest
    )
    before = spice.fingerprint(deck)
    put(model, "model nch mos1 type=p\n")
    after = spice.fingerprint(deck)
    assert before != after
    vec.write_bytes(b"\xff\x00")
    assert after != spice.fingerprint(deck)


def test_mode_guarantees_and_persistent_cache(tmp_path, monkeypatch):
    deck = put(tmp_path / "top.sp", "deck\n.include 'm.sp'\n")
    model = put(tmp_path / "m.sp", ".param w=10\n")
    db = tmp_path / "spice.db"
    cold = spice.fingerprint(deck, mode="metadata", cache=db)
    full = spice.fingerprint(deck)
    assert cold != full
    assert cold == spice.fingerprint(deck, mode="metadata")
    import importlib

    fp = importlib.import_module("spice_tools.fingerprint")
    fp._recent.clear()
    with monkeypatch.context() as patch:
        patch.setattr(fp, "_read", lambda *args: pytest.fail("unexpected warm read"))
        assert cold == spice.fingerprint(deck, mode="metadata", cache=db)
    timestamp = model.stat().st_mtime_ns
    put(model, ".param w=11\n")
    os.utime(model, ns=(timestamp, timestamp))
    assert cold == spice.fingerprint(deck, mode="metadata", cache=db)
    updated = spice.fingerprint(deck)
    assert full != updated
    os.utime(model, ns=(timestamp, timestamp + 10**9))
    assert updated == spice.fingerprint(deck)
    assert cold != spice.fingerprint(deck, mode="metadata", cache=db)
    put(model, '.include "deep.sp"\n')
    put(tmp_path / "deep.sp", ".param c=1f\n")
    assert "deep.sp" in names(
        spice.fingerprint_manifest(deck, mode="metadata", cache=db)
    )


@pytest.mark.parametrize("mode", ["checksum", "metadata"])
def test_search_order_corner_and_environment(tmp_path, mode):
    root = put(
        tmp_path / "main.scs",
        """include "${PDK}/lib.scs" section=tt
include "analog.scs"
""",
    )
    put(
        tmp_path / "pdk/lib.scs",
        """library Cells
section tt
include "typical.scs"
endsection tt
section ss
include "missing.scs"
endsection ss
endlibrary Cells
""",
    )
    put(tmp_path / "pdk/typical.scs", "parameters speed=1\n")
    put(tmp_path / "last/analog.scs", "")
    command = spice.parse_command(
        [
            "spectre",
            str(root),
            "-I",
            str(tmp_path / "first"),
            "-I",
            str(tmp_path / "last"),
            "+aps",
        ]
    )
    environment = {"PDK": "pdk", "IGNORED": "1"}
    opts: dict[str, Any] = dict(command=command, env=environment, mode=mode)
    first = spice.fingerprint_manifest(root, **opts)
    assert names(first) == {"main.scs", "analog.scs", "lib.scs", "typical.scs"}
    assert first["references"][1]["section"] == "tt"
    assert list(first["environment"]) == ["PDK"]
    assert first["profile"] == command.profile
    assert spice.fingerprint(root, **opts) == first["fingerprint"]
    environment["IGNORED"] = "2"
    assert spice.fingerprint(root, **opts) == first["fingerprint"]
    assert spice.fingerprint(root, env_vars=["IGNORED"], **opts) != first["fingerprint"]
    put(tmp_path / "first/analog.scs", "")
    shadow = spice.fingerprint(root, **opts)
    assert shadow != first["fingerprint"]
    environment["PDK"] = "./pdk"
    assert spice.fingerprint(root, **opts) != shadow
    with pytest.raises(spice.FingerprintError, match="unset.*PDK"):
        spice.fingerprint(root, env={}, command=command)
    put(root, 'include "pdk/lib.scs" section=ss\n')
    with pytest.raises(spice.FingerprintError, match="missing.scs"):
        spice.fingerprint(root, mode=mode)
    put(root, 'include "pdk/lib.scs" section=bad\n')
    with pytest.raises(spice.FingerprintError, match="missing library section"):
        spice.fingerprint(root, mode=mode)


def test_hspice_option_lib_cycle_and_control_cards(tmp_path):
    path = put(
        tmp_path / "main.sp",
        """title
.option search='model dir'
.lib 'models.lib' TT
.control
.include missing.ctl
.endc
.end
.include bad.inc
""",
    )
    put(
        tmp_path / "model dir/models.lib",
        """.lib TT
.inc 'nested.sp'
.endl TT
.lib SS
.inc 'wrong.sp'
.endl SS
""",
    )
    put(tmp_path / "model dir/nested.sp", '.include "../main.sp"\n.vec "tiny.vec"\n')
    put(tmp_path / "model dir/tiny.vec", '.inc "missing.lib"\n')
    data = spice.fingerprint_manifest(path, dialect="hspice")
    assert len(data["files"]) == 4
    assert names(data) == {"main.sp", "nested.sp", "models.lib", "tiny.vec"}
    assert len(data["search_paths"]) == 1
    assert data["fingerprint"] == spice.fingerprint(path, dialect="hspice")


def test_veriloga_static_includes_and_cli_inputs(tmp_path):
    deck = put(tmp_path / "top.scs", 'ahdl_include "example.va"\n')
    put(
        tmp_path / "example.va",
        '// `include "bad"\n/* `include "bad" */\n`include "disc.vams"\n',
    )
    put(tmp_path / "disc.vams", '`include "nested.h"\n')
    put(tmp_path / "nested.h", "discipline voltage\n")
    cfg = put(tmp_path / "cfg.scs", 'include "more.scs"\n')
    put(tmp_path / "more.scs", "parameters v=1\n")
    data = put(tmp_path / "limits.txt", 'include "leaf-only"\n')
    args = [
        "spectre",
        "+config",
        str(cfg),
        "+param",
        str(data),
        "+newEngine=turbo",
        "-raw",
        "missing.raw",
        "+log",
        "missing.log",
    ]
    manifest = spice.fingerprint_manifest(deck, command=args)
    assert names(manifest) == {
        "top.scs",
        "example.va",
        "disc.vams",
        "nested.h",
        "cfg.scs",
        "more.scs",
        "limits.txt",
    }
    assert spice.fingerprint(deck, command=args + ["+mt=4"]) != manifest["fingerprint"]
    assert (
        spice.fingerprint(deck, command=args, simulator_version="A")
        != manifest["fingerprint"]
    )
    with pytest.raises(spice.UnknownFileOption):
        spice.fingerprint(deck, command=[*args, "--unknown=unknown.vec"])
    put(tmp_path / "example.va", "`include UNRESOLVED\n")
    with pytest.raises(spice.FingerprintError, match="HDL include"):
        spice.fingerprint(deck)


def test_gzip_deck_and_ordered_ngspice_arguments(tmp_path):
    deck = tmp_path / "deck.cir.gz"
    text = b'demo\n.include "models.inc"\n'
    deck.write_bytes(gzip.compress(text, mtime=10))
    put(tmp_path / "models.inc", ".param a=1\n")
    put(tmp_path / "extra.cir", "additional deck\n")
    args = ["ngspice", "-b", "-c", str(tmp_path / "extra.cir"), "-Da=1", "-Da=2"]
    key = spice.fingerprint(deck, command=args)
    assert key != spice.fingerprint(deck, command=args[:-2] + list(reversed(args[-2:])))
    deck.write_bytes(gzip.compress(text, mtime=15))
    assert key != spice.fingerprint(deck, command=args)
    with pytest.raises(ValueError, match="conflicts"):
        spice.fingerprint(deck, dialect="spectre", command=args)


def test_cli_key_manifest_and_missing_file(tmp_path):
    path = put(tmp_path / "test.scs", 'vec_include "input.vec"\n')
    runner = CliRunner()
    failed = runner.invoke(main, ["fingerprint", str(path)])
    assert failed.exit_code == 1 and "input.vec" in failed.output
    assert "blake3:" not in failed.output
    put(tmp_path / "input.vec", "101")
    argv = [
        "fingerprint",
        str(path),
        "--mode",
        "metadata",
        "--cache",
        str(tmp_path / "db.sqlite"),
        "--env",
        "FOO=tracked-secret",
        "--command",
        "spectre +aps",
    ]
    key = runner.invoke(main, argv)
    assert key.exit_code == 0, key.output
    assert key.output.strip().startswith("blake3:")
    manifest = runner.invoke(main, [*argv, "--manifest"])
    assert json.loads(manifest.output)["fingerprint"] == key.output.strip()
    assert "tracked-secret" not in manifest.output


def test_stat_cache_still_checksums_every_byte(tmp_path):
    root = put(tmp_path / "parent.scs", 'include "a.scs"\nvec_include "input.vec"\n')
    cache = tmp_path / "cache.sqlite"
    put(tmp_path / "a.scs", "// a\n")
    put(tmp_path / "b.scs", "// b\n")
    vec = put(tmp_path / "input.vec", "123")
    first = spice.fingerprint(root, cache=cache)
    assert first == spice.fingerprint(root, cache=cache) == spice.fingerprint(root)
    info = vec.stat()
    put(vec, "321")
    os.utime(vec, ns=(info.st_atime_ns, info.st_mtime_ns))
    assert first != spice.fingerprint(root, cache=cache)
    info = root.stat()
    put(root, 'include "b.scs"\nvec_include "input.vec"\n')
    os.utime(root, ns=(info.st_atime_ns, info.st_mtime_ns))
    assert names(spice.fingerprint_manifest(root, cache=cache)) == {
        "parent.scs",
        "b.scs",
        "input.vec",
    }


def test_ngspice_profile_code_model_inputs_and_command_env(tmp_path):
    deck = put(
        tmp_path / "deck.cir",
        """test
.model src filesource (file="stim.txt" amploffset=[0])
.model logic d_source(input_file = "bus.txt")
.model next d_state(clk_delay=1n state_file="machine.txt")
.end
""",
    )
    for name in ("stim.txt", "bus.txt", "machine.txt"):
        put(tmp_path / "data" / name, '.include "leaf"\n')
    env = {"NGSPICE_INPUT_DIR": "data", "RUN": "typ"}
    command = ["ngspice", "-b", "-DRUN=$RUN", "deck.cir"]
    run = spice.fingerprint_manifest("deck.cir", command=command, env=env, cwd=tmp_path)
    assert names(run) == {"deck.cir", "stim.txt", "bus.txt", "machine.txt"}
    assert set(run["environment"]) == {"RUN", "NGSPICE_INPUT_DIR"}
    assert all(r["kind"] == "leaf" for r in run["references"] if r["line"] is not None)
    env["RUN"] = "slow"
    assert run["fingerprint"] != spice.fingerprint(
        deck, command=command, env=env, cwd=tmp_path
    )


def test_cli_deck_relative_to_run_directory(tmp_path):
    root = put(tmp_path / "top.scs", 'include "libs.scs"\n')
    put(tmp_path / "libs.scs", "global 0\n")
    invocation = "spectre top.scs +aps"
    result = CliRunner().invoke(
        main,
        ["fingerprint", "--cwd", str(tmp_path), "--command", invocation, root.name],
    )
    assert result.exit_code == 0, result.output
    assert result.output.strip() == spice.fingerprint(
        root, cwd=tmp_path, command=invocation
    )


def test_missing_nested_reference_fails_after_warm_cache(tmp_path):
    top = put(tmp_path / "test.scs", 'include "cell.scs"\n')
    leaf = put(tmp_path / "cell.scs", "parameters w=1\n")
    cache = tmp_path / "graph.db"
    spice.fingerprint(top, mode="metadata", cache=cache)
    leaf.unlink()
    with pytest.raises(spice.FingerprintError, match="test.scs:1.*cell.scs"):
        spice.fingerprint(top, mode="metadata", cache=cache)
