# Changelog

All notable changes to this project are documented here. The format is based
on [Keep a Changelog](https://keepachangelog.com/), and this project adheres
to [Semantic Versioning](https://semver.org/).

## [0.5.0] - 2026-12-04

### Added

- **UPC-A barcodes** (`"type": "upc_a"`, also `"upca"` and `"upc-a"`). The
  bars come from rubar-core's encoder and span `w`. `value` is 11 digits, or
  12 with a check digit; a wrong check digit or anything but digits raises
  `RupdfError`. With `human_readable`, the digits are drawn the retail way:
  the guard bars and the first and last digit's bars run five modules into
  the digits' band, digits 2-6 and 7-11 sit centred under each half, and the
  first and last digit sit outside the bars, one module clear. An `h` too
  short to leave room for the bars under the text raises.

## [0.4.3] - 2026-11-02

### Fixed

- **macOS wheels load on macOS 27.** Release builds no longer strip the
  extension module (`strip = "none"` in `[profile.release]`). With the
  Xcode 27 toolchain, Cargo's default strip left the symbol string table
  misaligned, and dyld on macOS 27 refused to load it (`mis-aligned LINKEDIT
  string pool`). Wheel size is unchanged. The published 0.4.2 macOS wheels
  were built with stripping disabled through an environment variable, so
  they are not affected; this makes it the default.

## [0.4.2] - 2026-11-02

### Fixed

- **Rendering is deterministic.** The same document now renders to
  byte-identical PDF bytes on every call and in every process, so callers
  can dedupe or cache PDFs by hashing them. Fonts, images and the
  opacity graphics states were kept in hash maps whose iteration order is
  randomized per map, which shuffled object numbers, object order and the
  order of page resource entries between runs. A text or fill alpha exactly
  halfway between two of the built-in opacity levels (95, 159 or 223) also
  snapped to either level at random; it now always takes the lower one.
  Font subsets are built from glyph ids in ascending order. Content is
  otherwise unchanged.

## [0.2.2] - 2026-07-24

### Added

- **`strikethrough` option on text elements.** When `"strikethrough": true`,
  a horizontal line is drawn through the text at the font's OS/2 strikeout
  position, spanning the exact rendered run width, in the text color. Line
  thickness also comes from the font's metrics; fonts lacking the OS/2
  strikeout table fall back to mid cap-height position and a 1/18-em rule.
  Because rupdf places the line using the same measured run width and
  aligned left edge it uses to draw the glyphs, the strike tracks left-,
  center-, and right-aligned text exactly. Defaults to `false`; applies to
  single-line `text` elements (not `textbox`).

## [0.2.1] - 2026-07-19

### Fixed

- **Textbox clipping no longer shears ascenders and descenders** in the
  `capline` and `baseline` vertical alignment modes. `capline` aligns the
  first line's cap top with the box top, placing ascenders (`b d f h k l`,
  i/j dots, diacritics) above the box; `baseline` aligns the last line's
  baseline with the box bottom, placing descenders (`g j p q y`) below it.
  The clip rect previously matched the exact box, cutting that ink off
  flat. The clip now extends by the overhang each mode implies
  (`ascender − cap_height` above for `capline`, the descender depth below
  for `baseline`), so mixed-case text renders whole. Line-overflow
  clipping and the other alignment modes are unchanged.

### Changed

- `__version__` is read from package metadata instead of being hardcoded,
  so it can no longer drift from the built wheel's version.

## [0.2.0] - 2026-05-13

### Added

- **Font fallback chains** on `text` and `textbox` elements. A new
  `font_fallback: list[str]` field accepts an ordered list of font aliases
  tried in turn for characters absent from the primary font's cmap. The
  primary font still drives metrics (baseline, ascender, descender,
  line-height, cap-height); fallback chars share that baseline. Used to
  render emoji, CJK, Arabic, Cyrillic, etc. without crashing or showing
  tofu. Wrapping in `textbox` honors per-character advances across mixed
  fonts. Fallback fonts that no character resolves to are not embedded.
- **`missing_glyph_policy`** field on `text` and `textbox` elements,
  accepting `"drop"` (default) or `"raise"`. Controls what happens when no
  font in the chain covers a character.

### Changed

- **Default behavior on uncovered characters: previously raised
  `RupdfError::MissingGlyph`; now silently drops the character.** The old
  behavior is available via `missing_glyph_policy: "raise"`. This matches
  what every other PDF renderer (browsers, ReportLab, FPDF) does by
  default and unblocks rendering of user-supplied text containing emoji
  or codepoints outside the embedded font's coverage.
- Per-character cmap lookups now live in `src/runs.rs`. Internal-only
  refactor; PDF output is byte-identical for documents that don't have
  uncovered characters or fallback chains.

### Removed

- `LoadedFont::glyph_id`, `LoadedFont::text_width`, and
  `LoadedFont::wrap_text` (Rust-only internal API). Their work moved into
  `crate::runs::{resolve, measure, wrap}`, which operate over the font
  chain rather than a single font.
- `FontEmbedder::use_char`, `use_text`, and `encode_text`. Callers now
  pre-resolve characters via `runs::resolve` and register them with the
  new `FontEmbedder::use_glyph(ch, glyph_id)`. The Python API is
  unaffected.
