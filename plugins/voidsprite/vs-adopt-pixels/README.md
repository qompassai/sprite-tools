# vs-adopt-pixels — "adopt pixels tools" for VoidSprite

A native Rust plugin (VoidSprite SDK v1, `cdylib`) that denoises pixel
art the palette-friendly way — no blur, no new colors: a pixel whose
color is shared by too few of its neighbors is an *orphan*, and it is
rewritten ("adopted") to the most frequent neighbor color.

This is a Rust re-authoring of the **Adopt Pixels** Aseprite extension
by Astropulse (CC-BY-4.0, https://astropulse.gumroad.com/l/AdoptPixels).
The Lua original served as the behavioral spec; the port is pixel-exact
against it (see *Test* below).

- Display name: **adopt pixels tools**
- Version: **1.0.0**
- Authors: **Pax (Qompass AI)**
- Filter: **Adopt Pixels: adopt orphan pixels**
- Zero dependencies. Release profile uses `panic = "abort"` so a panic
  can never unwind across the FFI boundary into the host.

## The algorithm

For each pixel, count how many of its 8 neighbors share its exact
packed color value (all four channels — a semi-transparent twin of the
field color is a different value, and an orphan). If the count is below
the **orphan threshold**, the pixel is adopted to the *modal* neighbor
value: the most frequent of the 8 neighbor values, ties broken toward
the value whose first occurrence in scan order (NW, N, NE, W, E, SW, S,
SE) is earliest. The pass repeats for the configured **iterations**.

Behavioral details that are easy to get wrong, all measured against the
original running under Aseprite 1.3.18.6 rather than assumed:

- **Out-of-bounds neighbors read as `0xFFFFFFFF`** (the spec host's
  `Image:getPixel` out-of-bounds value) and take part in the frequency
  counts. So border pixels have an extra phantom "color" competing to
  adopt them.
- **`0xFFFFFFFF` is never adopted.** When the modal neighbor value is
  `0xFFFFFFFF`, the pixel is left unchanged (the original's
  `~= 4294967295` guard). Consequences: corner orphans always survive
  (5 of their 8 neighbor slots are out of bounds); a pixel can never be
  adopted *into* opaque white, which packs to the same value; a 1×1 or
  2×2 layer is entirely inert.
- **Iteration 1 decides from a snapshot** of the layer; **iterations
  2+ run in place**, scanning column by column (x outer, y inner), so a
  decision sees the new values of already-scanned neighbors. (In the
  original this falls out of `tex = img` aliasing the read and write
  buffers after the first pass.) The test suite carries a witness
  pattern whose second pass provably differs between the two semantics,
  checked against the original.
- **The core never inspects channels** — it compares and copies whole
  `u32` values — so it is invariant under any fixed byte permutation of
  the pixel word. The same code serves this host's `0xAARRGGBB` packing
  and the spec host's Aseprite packing verbatim.

## Parameters (host-built dialog)

| Parameter            | Range | Default | Meaning                                            |
|----------------------|-------|---------|----------------------------------------------------|
| `orphan threshold`   | 1–5   | 1       | Same-color neighbors required to *keep* a pixel    |
| `denoise iterations` | 1–10  | 1       | Passes over the layer                              |

These are the original's slider ranges and defaults. Values read back
from the host are clamped into range defensively
(`AdoptPixelsParams::from_raw`); the dialog already constrains them, so
a clamp firing means a misbehaving host, and a sane clamp beats failing
the whole filter.

With the default threshold of 1, only pixels that match *none* of their
neighbors are adopted — true strays. Higher thresholds progressively
eat small features: at threshold 5, a solid 2×2 block (3 same-color
neighbors per pixel) is adopted away entirely.

## Build

Prerequisites: a Rust toolchain (pinned: see `rust-toolchain.toml`;
validated on 1.96.0 stable) and — for the load test — VoidSprite plus
Xvfb on the test machine.

```sh
cargo build --release        # zero warnings expected
```

The release artifact is `target/release/libvs_adopt_pixels.so`.

### Install (manual)

```sh
mkdir -p ~/.config/voidsprite/plugins
cp target/release/libvs_adopt_pixels.so ~/.config/voidsprite/plugins/
```

VoidSprite loads it at startup and logs
`Loaded plugin: adopt pixels tools`. The filter appears in the filter
menu as **Adopt Pixels: adopt orphan pixels**, with the two parameters
above in a dialog. Filters run inside the host's own undo scope, so the
operation is undoable.

## Test

```sh
cargo test
```

The suite has three parts:

- **Pure core** (synthetic buffers, no host involved): modal majority
  and tie-breaking; lone orphan adopted; corner orphan survives while
  an edge orphan is adopted; the sentinel-colored field case; threshold
  vs a 2×2 block; parameter clamping; geometry contract panics.
- **Parity battery** (`tests/fixtures/`, 19 fixtures): sprite patterns
  with their expected outputs produced by running the *unmodified*
  original under Aseprite 1.3.18.6 headless (the oracle twin-run was
  byte-identical). The core must reproduce every output pixel-exactly,
  and a twin run of the core must be byte-identical to itself
  (determinism, D-1397). The battery includes edge/corner orphans,
  tie-breaks, alpha-distinct twins, multi-iteration runs up to 10, and
  the in-place witness pattern.
- **FFI boundary** (a fake in-process host implementing just the SDK
  entries the plugin uses): `pluginInit` registers the filter under the
  right display name with the two correctly-ranged parameters; the real
  `extern "C"` filter callback adopts a synthetic layer's orphan and
  reports the count; a non-RGBA (indexed) layer is refused with an
  error and left byte-identical.

## Limits (read before running this on real art)

- **It cannot tell intentional single pixels from noise.** Sparkles,
  stars, single-pixel highlights, and dithering are orphans by this
  definition and will be adopted at threshold 1. Run it on a copy, or
  don't run it on art that uses deliberate strays.
- **It never adopts into `0xFFFFFFFF`.** Art that needs orphans pulled
  *into* opaque white won't get it from this filter; that refusal is
  the original's sentinel behavior, kept deliberately for parity.
- **It works per layer.** The host passes the active layer to the
  filter; other layers are untouched.
- **Always run on a copy.** The operation rewrites pixels in place —
  adopted pixels are gone. The host provides undo for the filter, but a
  backup layer (or file) is the only real safety net.

## ABI notes

- Exports, all `extern "C"`: `pluginInit`, `voidspriteSDKVersion`,
  `getPluginName`, `getPluginVersion`, `getPluginDescription`,
  `getPluginAuthors`.
- `src/lib.rs` carries a `#[repr(C)]` transcription of `struct
  voidspriteSDK` with compile-time `size_of`/`offset_of` assertions
  against values measured from the real `voidsprite_sdk_c.h` (size 288,
  fields at 8-byte strides; see the `const _` assertion block). The C
  header packs the struct to align 1 while Rust uses align 8 — every
  offset and the total size are identical, so the transcription reads
  the host's table correctly.
- `unsafe` is confined to three thin wrappers: dereferencing the SDK
  table pointer in `pluginInit`, reading the `VSPLayerInfo` out-pointer
  (freed with the host's `util_free` on every path), and borrowing the
  host-owned pixel buffer as a slice. Each site documents the host
  contract it relies on.
- Non-RGBA (indexed) layers are refused: their "pixels" are palette
  indices, not packed colors, and interpreting them as colors would
  corrupt art.
- Hard caps: dimensions above 32768 px per axis are rejected; layers
  above 2²⁶ pixels (~256 MiB snapshot) are rejected with a notification
  instead of attempting the allocation.

## License and attribution

The port is Apache-2.0, matching the organization's convention. The
original Adopt Pixels extension is by **Astropulse** and is licensed
**CC-BY-4.0** (per its `package.json`); this port is an independent
re-authoring from that extension's behavior, with attribution recorded
here and in the crate docs.
