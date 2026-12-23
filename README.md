# rxcursor

Fast SVG → XCursor theme generator for Bibata-style cursor configs.

Given an SVG directory and an `x.build.toml` (the same config used by Bibata's
`ctgen`/`build_hyprcursor.py` flow), it renders every cursor frame at all
`x11_sizes` with `resvg` in parallel and writes a standard XCursor theme:

- `cursors/` — XCursor files plus symlinks for `x11_symlinks`
- `index.theme` — theme metadata

It does not alter other directories in the output (e.g. `hyprcursors/` and
`manifest.hl` produced by `build_hyprcursor.py`), so both themes can live in
the same theme directory.

## Build

```sh
cargo build --release
```

## Usage

```sh
rxcursor \
  --svg-dir /path/to/svg/modern \
  --config /path/to/configs/normal/x.build.toml \
  --name Bibata-MyTheme \
  --output ~/.local/share/icons/Bibata-MyTheme
```

Hotspots are scaled from the 256×256 SVG canvas to each size. Animated cursors
(`png = 'wait-*.png'`, etc.) use `x11_delay` from `fallback_settings` as the
frame delay.
