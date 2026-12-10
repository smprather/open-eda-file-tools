# spice-netlist-syntax

Parser and syntax IR for Berkeley SPICE netlists — the 1970s
circuit-simulation netlist format (HSPICE, ngspice, Spectre-SPICE, and
LTspice dialects). Not the Spice programming language, and not the SPICE
display protocol.

This is the std-only syntax layer extracted from
[`spice-netlist-ls`](https://github.com/smprather/spice-netlist-ls):
tokenizing, line continuations, comments, dialect detection, and
statement parsing into a small IR (`File`/`Stmt`/`Subckt`/`Instance`/
`Directive`/`Param`). No simulation, expression evaluation, or
formatting lives here.

## Local stash

This copy lives in `crates/spice-netlist-syntax` in the
`open-eda-file-tools` repository and is maintained there. `core` depends
on it by path, so building SPICE support needs no crates.io index or
download. The crates.io publication of the same crate remains the
upstream consumed by `spice-netlist-ls`; fixes made here are not
automatically published there.

## Use

```toml
[dependencies]
spice-netlist-syntax = { path = "crates/spice-netlist-syntax" }
```

```rust
use spice_netlist_syntax::{detect_dialect, get_dialect, parse_str};

let text = "demo\nR1 a b 1k\n";
let file = parse_str(text, get_dialect(detect_dialect(text)));
```

Consumers: `spice-netlist-ls` (formatter/language server) and
`open-eda-file-tools` (structural reader, `core::spice`).

## License

MIT
