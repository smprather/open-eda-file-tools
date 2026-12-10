# SPICE documentation notes

Reference material for `spice-tools`, the structural SPICE netlist
reader. Nothing from a third-party source is copied into this
repository; the table below records what is referenced rather than
included.

## Referenced, not included

| Source | License | Notes |
| --- | --- | --- |
| [ngspice](https://ngspice.sourceforge.io) source | Modified BSD | The open-source SPICE dialect this reader most often meets in the wild; consulted for card syntax, not copied. |
| ngspice manual | CC-BY-SA | Dialect and device-card reference; linked, not redistributed. |
| HSPICE / Spectre vendor manuals | proprietary | Dialects are accepted via the shared parser's dialect detectors; vendor text is not reproduced here. |

## The parser used

The grammar this reader consumes is `crates/spice-netlist-syntax`, the
local copy this repository maintains and depends on by path, extracted
from [`spice-netlist-ls`](https://github.com/smprather/spice-netlist-ls)
(MIT, same author) and originally published on crates.io as `0.1.0`:
tokenizing, continuations, comments, dialect detection, and statement
parsing. A path dependency means SPICE builds need no crates.io index
or download, which matters on deployment machines with no index
access. Every other crate still comes from `vendor/cargo`. There is no
SPICE grammar under `core/src` — `core/src/spice.rs` maps the local
parser's statement tree onto the placeholder model described in
[`../spice.md`](../spice.md). Grammar fixes belong in
`crates/spice-netlist-syntax`; they are not automatically upstream in
the crates.io publication or in `spice-netlist-ls`.
