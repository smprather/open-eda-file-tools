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

The grammar this reader consumes is the
`spice-netlist-syntax` crates.io dependency (vendored under
`vendor/cargo` for offline builds), extracted from
[`spice-netlist-ls`](https://github.com/smprather/spice-netlist-ls)
(MIT, same author): tokenizing, continuations, comments, dialect
detection, and statement parsing. There is no SPICE grammar under
`core/src` — `core/src/spice.rs` maps the shared parser's statement
tree onto the placeholder model described in [`../spice.md`](../spice.md).
