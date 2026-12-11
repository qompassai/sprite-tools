//! vs-adopt-pixels — "adopt pixels tools" native plugin for VoidSprite
//! (SDK v1).
//!
//! One filter, "Adopt Pixels: adopt orphan pixels": a pixel whose color
//! is shared by fewer than `threshold` of its 8 neighbors is an
//! *orphan*; it is rewritten ("adopted") to the most frequent neighbor
//! color. The pass repeats `iterations` times. This is a Rust
//! re-authoring of the Adopt Pixels Aseprite extension by Astropulse
//! (CC-BY-4.0); the Lua original is the behavioral spec, and the port is
//! pixel-exact against it (see the parity battery in the tests).
//!
//! Behavioral details that parity depends on, all measured against the
//! original running under Aseprite 1.3.18.6:
//!
//! - Neighbor reads outside the layer return `0xFFFF_FFFF` — the host's
//!   out-of-bounds value — and that value takes part in the frequency
//!   count like any other color. It is, however, never *adopted*: when
//!   the modal neighbor value is `0xFFFF_FFFF` the pixel is left
//!   unchanged. (In the original this is the `~= 4294967295` guard.)
//!   One visible consequence: corner orphans always survive (5 of their
//!   8 neighbor slots are out of bounds), and a pixel can never be
//!   adopted *into* opaque white, which packs to the same value.
//! - Ties in the frequency count break toward the value whose first
//!   occurrence in scan order (NW, N, NE, W, E, SW, S, SE) is earliest.
//! - Iteration 1 reads a pristine snapshot of the layer. Iterations
//!   2..=n run *in place* (in the original, `tex = img` aliases the two
//!   buffers after the first pass), scanning column by column (x outer,
//!   y inner), so within those passes a pixel's decision sees the new
//!   values of already-scanned neighbors.
//! - The core compares and copies whole `u32` pixel values and never
//!   inspects channels, so it is invariant under any fixed byte
//!   permutation of the pixel word: the same code serves the VoidSprite
//!   host's `0xAARRGGBB` packing and the spec host's Aseprite packing
//!   verbatim, and the one special value (`0xFFFF_FFFF`) is the same in
//!   both.
//!
//! Layout of this crate, top to bottom: plugin identity, the SDK
//! transcription (the FFI contract), validated parameters, the pure
//! adopt-pixels core (no host, no `unsafe`, fully unit-testable), thin
//! FFI wrappers, the six exported entry points, and the tests.
//!
//! Safety posture: `unsafe` appears only where the host hands us raw
//! memory — dereferencing the SDK table pointer once in `pluginInit`,
//! reading the `VSPLayerInfo` out-pointer, and building a slice over the
//! host-owned pixel buffer. Each of those sites carries a local SAFETY
//! comment naming the host contract it relies on. Panics never cross the
//! FFI boundary: the exported functions contain no `unwrap`, no `expect`,
//! and no indexing that the preceding validation has not already bounded;
//! release builds additionally set `panic = "abort"`.

#![deny(unsafe_op_in_unsafe_fn)]

use core::ffi::{c_char, c_double, c_int, c_void};
use core::mem::{align_of, offset_of, size_of};
use core::sync::atomic::{AtomicPtr, Ordering};
use std::ffi::CString;

/* ------------------------------------------------------------------ */
/* Plugin identity.                                                    */
/* ------------------------------------------------------------------ */

/// Display name shown by the host at load ("Loaded plugin: adopt pixels tools").
const PLUGIN_NAME: &[u8] = b"adopt pixels tools\0";
const PLUGIN_VERSION: &[u8] = b"1.0.0\0";
const PLUGIN_DESCRIPTION: &[u8] = b"Adopt Pixels filter: rewrites orphan pixels to the most frequent neighbor color (Rust port of the Adopt Pixels Aseprite extension by Astropulse, CC-BY-4.0).\0";
const PLUGIN_AUTHORS: &[u8] = b"Pax (Qompass AI)\0";

/// Name under which the filter registers (shown in the host's filter menu).
const FILTER_DISPLAY_NAME: &[u8] = b"Adopt Pixels: adopt orphan pixels\0";

/// Notification title for success/error popups.
const NOTIFY_TITLE: &[u8] = b"Adopt Pixels\0";

/// SDK version this plugin targets (matches `VS_SDK_VERSION` in the C header).
const VS_SDK_VERSION: c_int = 1;

/// Layer-type bit from the C header (`VSP_LAYER_RGBA`). Only RGBA layers
/// carry packed-color pixels, so any other layer type is refused.
const VSP_LAYER_RGBA: i32 = 0x01;

/* ------------------------------------------------------------------ */
/* Filter parameters (declared to the host; it builds the dialog).     */
/* ------------------------------------------------------------------ */

/// Parameter names are part of the plugin's UI contract; keep them stable.
const PARAM_THRESHOLD: &[u8] = b"orphan threshold\0";
const PARAM_ITERATIONS: &[u8] = b"denoise iterations\0";

const THRESHOLD_MIN: c_int = 1;
const THRESHOLD_MAX: c_int = 5;
const THRESHOLD_DEFAULT: c_int = 1;

const ITERATIONS_MIN: c_int = 1;
const ITERATIONS_MAX: c_int = 10;
const ITERATIONS_DEFAULT: c_int = 1;

/* ------------------------------------------------------------------ */
/* Hard bounds: every allocation and loop in the filter is capped.      */
/* ------------------------------------------------------------------ */

/// Largest layer dimension accepted per axis (px). Real pixel-art layers
/// are orders of magnitude smaller; anything beyond is a corrupt host
/// value, not art.
const DIM_MAX: i32 = 32_768;

/// Largest pixel count accepted. The algorithm snapshots the layer at 4
/// bytes/px, so this caps the transient allocation at 256 MiB.
const PIXEL_COUNT_MAX: usize = 1 << 26;

/// The value a neighbor read outside the layer returns, and the one
/// value that is never adopted. In the spec host (Aseprite) this is what
/// `Image:getPixel` returns out of bounds — measured, not assumed — and
/// it is also the packing of opaque white in both hosts' pixel formats.
const PIXEL_OUT_OF_BOUNDS: u32 = 0xFFFF_FFFF;

/// Neighbor offsets in the original's scan order: NW, N, NE, W, E, SW,
/// S, SE. The order is observable: frequency ties break toward the value
/// whose first occurrence in this order is earliest.
const NEIGHBOR_OFFSETS: [(i32, i32); 8] = [
    (-1, -1),
    (0, -1),
    (1, -1),
    (-1, 0),
    (1, 0),
    (-1, 1),
    (0, 1),
    (1, 1),
];

/* ------------------------------------------------------------------ */
/* SDK transcription: mechanical Rust rendering of voidsprite_sdk_c.h   */
/* (VoidSprite SDK v1). Field order, types, and offsets match the C    */
/* header exactly; see the const assertions below.                     */
/* ------------------------------------------------------------------ */

/// Opaque host handle: a VoidSprite layer. Never dereferenced; only
/// passed back to SDK functions.
pub enum VspLayer {}

/// Opaque host handle: a registered filter (the dialog handle).
pub enum VspFilter {}

/// Opaque host handle: the editor session.
pub enum VspEditorContext {}

/// Opaque host handle: a registered brush.
pub enum VspBrush {}

/// Opaque host handle: a registered file exporter.
pub enum VspFileExporter {}

/// Opaque C `FILE` (only ever passed back to host functions).
pub enum CFile {}

/// `void (*filterFunction)(VSPLayer* layer, VSPFilter* filter)`
pub type FilterCallback = Option<extern "C" fn(layer: *mut VspLayer, filter: *mut VspFilter)>;
/// `VSPLayer* (*importFunction)(char* path)`
pub type LayerImportFn = Option<extern "C" fn(path: *mut c_char) -> *mut VspLayer>;
/// `bool (*canImportFunction)(char* path)`
pub type CanImportFn = Option<extern "C" fn(path: *mut c_char) -> bool>;
/// `bool (*exportFunction)(VSPLayer* layer, char* path)`
pub type LayerExportFn = Option<extern "C" fn(layer: *mut VspLayer, path: *mut c_char) -> bool>;
/// `bool (*canExportFunction)(VSPLayer* layer)`
pub type CanExportFn = Option<extern "C" fn(layer: *mut VspLayer) -> bool>;
/// `void (*clickAt)(VSPBrush*, VSPEditorContext*, int x, int y)`
pub type BrushClickFn =
    Option<extern "C" fn(brush: *mut VspBrush, editor: *mut VspEditorContext, x: c_int, y: c_int)>;
/// `void (*dragAt)(VSPBrush*, VSPEditorContext*, int xFrom, int yFrom, int xTo, int yTo)`
pub type BrushDragFn = Option<
    extern "C" fn(
        brush: *mut VspBrush,
        editor: *mut VspEditorContext,
        x_from: c_int,
        y_from: c_int,
        x_to: c_int,
        y_to: c_int,
    ),
>;
/// `void (*releaseAt)(VSPBrush*, VSPEditorContext*, int x, int y)`
pub type BrushReleaseFn =
    Option<extern "C" fn(brush: *mut VspBrush, editor: *mut VspEditorContext, x: c_int, y: c_int)>;
/// `void (*action)(VSPEditorContext* editor)`
pub type EditorActionFn = Option<extern "C" fn(editor: *mut VspEditorContext)>;

/// `struct voidspriteSDK` — the host's function table.
///
/// Each C function pointer becomes `Option<extern "C" fn(..)>`, which is
/// null-pointer optimized, so NULL table entries are representable and
/// every use site checks for them.
///
/// Ground truth, measured on the build host by compiling a probe against
/// the real `voidsprite_sdk_c.h`: size 288, fields at 8-byte strides from
/// offset 0. The C header `#pragma pack(1)`s the struct to align 1; Rust
/// `#[repr(C)]` uses align 8. All 36 members are 8-byte pointers, so every
/// offset — and the total size — is identical; alignment is the only
/// difference, and it is immaterial when the host hands us a pointer to
/// its own table.
///
/// Contract: the host fills this table once and it stays valid for the
/// plugin's lifetime. Individual entries may be NULL.
#[repr(C)]
pub struct VoidSpriteSdk {
    pub util_fopen_utf8:
        Option<extern "C" fn(path_utf8: *mut c_char, mode: *const c_char) -> *mut CFile>,
    pub register_filter: Option<
        extern "C" fn(name: *const c_char, filter_function: FilterCallback) -> *mut VspFilter,
    >,
    pub register_layer_importer: Option<
        extern "C" fn(
            name: *const c_char,
            extension: *const c_char,
            layer_types: c_int,
            matching_exporter: *mut VspFileExporter,
            import_function: LayerImportFn,
            can_import_function: CanImportFn,
        ),
    >,
    pub register_layer_exporter: Option<
        extern "C" fn(
            name: *const c_char,
            extension: *const c_char,
            layer_types: c_int,
            export_function: LayerExportFn,
            can_export_function: CanExportFn,
        ) -> *mut VspFileExporter,
    >,
    pub layer_alloc_new:
        Option<extern "C" fn(layer_type: c_int, width: c_int, height: c_int) -> *mut VspLayer>,
    pub layer_free: Option<extern "C" fn(layer: *mut VspLayer)>,
    pub layer_get_info: Option<extern "C" fn(layer: *mut VspLayer) -> *mut VspLayerInfo>,
    pub layer_set_pixel:
        Option<extern "C" fn(layer: *mut VspLayer, x: c_int, y: c_int, color: u32)>,
    pub layer_get_pixel: Option<extern "C" fn(layer: *mut VspLayer, x: c_int, y: c_int) -> u32>,
    pub layer_get_raw_pixel_data: Option<extern "C" fn(layer: *mut VspLayer) -> *mut u32>,
    pub filter_new_bool_parameter:
        Option<extern "C" fn(filter: *mut VspFilter, name: *const c_char, default_value: bool)>,
    pub filter_new_int_parameter: Option<
        extern "C" fn(
            filter: *mut VspFilter,
            name: *const c_char,
            min_value: c_int,
            max_value: c_int,
            default_value: c_int,
        ),
    >,
    pub filter_new_double_parameter: Option<
        extern "C" fn(
            filter: *mut VspFilter,
            name: *const c_char,
            min_value: c_double,
            max_value: c_double,
            default_value: c_double,
        ),
    >,
    pub filter_new_double_range_parameter: Option<
        extern "C" fn(
            filter: *mut VspFilter,
            name: *const c_char,
            min_value: c_double,
            max_value: c_double,
            default_value_low: c_double,
            default_value_high: c_double,
            color: u32,
        ),
    >,
    pub filter_get_double_value:
        Option<extern "C" fn(filter: *mut VspFilter, name: *const c_char) -> c_double>,
    pub filter_get_int_value:
        Option<extern "C" fn(filter: *mut VspFilter, name: *const c_char) -> c_int>,
    pub filter_get_range_value1:
        Option<extern "C" fn(filter: *mut VspFilter, name: *const c_char) -> c_double>,
    pub filter_get_range_value2:
        Option<extern "C" fn(filter: *mut VspFilter, name: *const c_char) -> c_double>,
    pub filter_get_bool_value:
        Option<extern "C" fn(filter: *mut VspFilter, name: *const c_char) -> bool>,
    pub util_free: Option<extern "C" fn(ptr: *mut c_void)>,
    pub editor_get_active_color: Option<extern "C" fn(editor: *mut VspEditorContext) -> u32>,
    pub editor_get_num_layers: Option<extern "C" fn(editor: *mut VspEditorContext) -> c_int>,
    pub editor_get_layer:
        Option<extern "C" fn(editor: *mut VspEditorContext, index: c_int) -> *mut VspLayer>,
    pub editor_get_active_layer:
        Option<extern "C" fn(editor: *mut VspEditorContext) -> *mut VspLayer>,
    pub register_brush: Option<
        extern "C" fn(
            name: *const c_char,
            tooltip: *const c_char,
            double_pos_precision: bool,
            click_at: BrushClickFn,
            drag_at: BrushDragFn,
            release_at: BrushReleaseFn,
        ) -> *mut VspBrush,
    >,
    pub editor_set_pixel:
        Option<extern "C" fn(editor: *mut VspEditorContext, x: c_int, y: c_int, color: u32)>,
    pub vsp_post_notification: Option<
        extern "C" fn(title: *const c_char, message: *const c_char, color: u32, duration_ms: c_int),
    >,
    pub vsp_post_success_notification:
        Option<extern "C" fn(title: *const c_char, message: *const c_char)>,
    pub vsp_post_error_notification:
        Option<extern "C" fn(title: *const c_char, message: *const c_char)>,
    pub editor_undo_push_layer_state:
        Option<extern "C" fn(editor: *mut VspEditorContext, layer: *mut VspLayer)>,
    pub register_editor_action: Option<extern "C" fn(name: *const c_char, action: EditorActionFn)>,
    pub editor_flatten_image: Option<extern "C" fn(editor: *mut VspEditorContext) -> *mut VspLayer>,
    pub editor_flatten_frame:
        Option<extern "C" fn(editor: *mut VspEditorContext, index: c_int) -> *mut VspLayer>,
    pub editor_get_num_frames: Option<extern "C" fn(editor: *mut VspEditorContext) -> c_int>,
    pub editor_get_active_frame_index:
        Option<extern "C" fn(editor: *mut VspEditorContext) -> c_int>,
    pub vsp_get_localized_string: Option<extern "C" fn(key: *const c_char) -> *const c_char>,
}

/// `struct VSPLayerInfo` — three packed `int32`s; the C `#pragma pack(1)`
/// changes nothing here since every member is already 4-byte aligned.
#[repr(C)]
pub struct VspLayerInfo {
    pub layer_type: i32,
    pub width: i32,
    pub height: i32,
}

/// Layout assertions against the C header ground truth (offsets measured
/// by compiling a probe against `voidsprite_sdk_c.h` on the build host).
/// If the SDK ever gains, loses, or reorders a field, these fail loudly
/// at compile time instead of misreading the host's table.
const _: () = {
    assert!(size_of::<VoidSpriteSdk>() == 288);
    assert!(align_of::<VoidSpriteSdk>() == 8);
    assert!(offset_of!(VoidSpriteSdk, util_fopen_utf8) == 0);
    assert!(offset_of!(VoidSpriteSdk, register_filter) == 8);
    assert!(offset_of!(VoidSpriteSdk, register_layer_importer) == 16);
    assert!(offset_of!(VoidSpriteSdk, register_layer_exporter) == 24);
    assert!(offset_of!(VoidSpriteSdk, layer_alloc_new) == 32);
    assert!(offset_of!(VoidSpriteSdk, layer_free) == 40);
    assert!(offset_of!(VoidSpriteSdk, layer_get_info) == 48);
    assert!(offset_of!(VoidSpriteSdk, layer_set_pixel) == 56);
    assert!(offset_of!(VoidSpriteSdk, layer_get_pixel) == 64);
    assert!(offset_of!(VoidSpriteSdk, layer_get_raw_pixel_data) == 72);
    assert!(offset_of!(VoidSpriteSdk, filter_new_bool_parameter) == 80);
    assert!(offset_of!(VoidSpriteSdk, filter_new_int_parameter) == 88);
    assert!(offset_of!(VoidSpriteSdk, filter_new_double_parameter) == 96);
    assert!(offset_of!(VoidSpriteSdk, filter_new_double_range_parameter) == 104);
    assert!(offset_of!(VoidSpriteSdk, filter_get_double_value) == 112);
    assert!(offset_of!(VoidSpriteSdk, filter_get_int_value) == 120);
    assert!(offset_of!(VoidSpriteSdk, filter_get_range_value1) == 128);
    assert!(offset_of!(VoidSpriteSdk, filter_get_range_value2) == 136);
    assert!(offset_of!(VoidSpriteSdk, filter_get_bool_value) == 144);
    assert!(offset_of!(VoidSpriteSdk, util_free) == 152);
    assert!(offset_of!(VoidSpriteSdk, editor_get_active_color) == 160);
    assert!(offset_of!(VoidSpriteSdk, editor_get_num_layers) == 168);
    assert!(offset_of!(VoidSpriteSdk, editor_get_layer) == 176);
    assert!(offset_of!(VoidSpriteSdk, editor_get_active_layer) == 184);
    assert!(offset_of!(VoidSpriteSdk, register_brush) == 192);
    assert!(offset_of!(VoidSpriteSdk, editor_set_pixel) == 200);
    assert!(offset_of!(VoidSpriteSdk, vsp_post_notification) == 208);
    assert!(offset_of!(VoidSpriteSdk, vsp_post_success_notification) == 216);
    assert!(offset_of!(VoidSpriteSdk, vsp_post_error_notification) == 224);
    assert!(offset_of!(VoidSpriteSdk, editor_undo_push_layer_state) == 232);
    assert!(offset_of!(VoidSpriteSdk, register_editor_action) == 240);
    assert!(offset_of!(VoidSpriteSdk, editor_flatten_image) == 248);
    assert!(offset_of!(VoidSpriteSdk, editor_flatten_frame) == 256);
    assert!(offset_of!(VoidSpriteSdk, editor_get_num_frames) == 264);
    assert!(offset_of!(VoidSpriteSdk, editor_get_active_frame_index) == 272);
    assert!(offset_of!(VoidSpriteSdk, vsp_get_localized_string) == 280);
    assert!(size_of::<VspLayerInfo>() == 12);
    assert!(offset_of!(VspLayerInfo, layer_type) == 0);
    assert!(offset_of!(VspLayerInfo, width) == 4);
    assert!(offset_of!(VspLayerInfo, height) == 8);
};

/* ------------------------------------------------------------------ */
/* Validated parameters.                                               */
/* ------------------------------------------------------------------ */

/// Validated adopt-pixels parameters.
///
/// Invariants (established by `from_raw`, which clamps): `threshold`
/// in 1..=5, `iterations` in 1..=10 — the same ranges the original's
/// dialog sliders declare.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AdoptPixelsParams {
    threshold: u8,
    iterations: u8,
}

impl AdoptPixelsParams {
    /// Build from raw host dialog values, clamping each into its declared
    /// range. Clamping (rather than rejecting) is deliberate: the host
    /// dialog already constrains the range, so an out-of-range value can
    /// only come from a misbehaving host, and failing the whole filter
    /// over it would be worse than a sane clamp.
    fn from_raw(threshold: c_int, iterations: c_int) -> Self {
        Self {
            threshold: clamp_param(threshold, THRESHOLD_MIN, THRESHOLD_MAX),
            iterations: clamp_param(iterations, ITERATIONS_MIN, ITERATIONS_MAX),
        }
    }
}

/// Clamp a host-supplied `c_int` into `[lo, hi]` (both within `u8` range).
fn clamp_param(value: c_int, lo: c_int, hi: c_int) -> u8 {
    debug_assert!((0..=u8::MAX as c_int).contains(&lo));
    debug_assert!((0..=u8::MAX as c_int).contains(&hi));
    debug_assert!(lo <= hi);
    value.clamp(lo, hi) as u8
}

/* ------------------------------------------------------------------ */
/* Pure adopt-pixels core: no host, no unsafe, fully unit-testable.    */
/* ------------------------------------------------------------------ */

/// Read the pixel at `(x, y)` from `source`, or `PIXEL_OUT_OF_BOUNDS`
/// when the position lies outside the layer — the spec host's measured
/// out-of-bounds behavior, which the algorithm's frequency counts rely
/// on (border pixels genuinely have fewer in-layer neighbors, and the
/// out-of-bounds value fills the remaining slots).
///
/// Contract: `source.len() == width * height`. Coordinates are `i32`
/// because neighbor arithmetic steps one pixel past the edges; layer
/// dimensions are capped at `DIM_MAX`, so the casts cannot truncate.
fn pixel_at(source: &[u32], width: usize, height: usize, x: i32, y: i32) -> u32 {
    if x < 0 || y < 0 || x >= width as i32 || y >= height as i32 {
        return PIXEL_OUT_OF_BOUNDS;
    }
    source[y as usize * width + x as usize]
}

/// The 8 neighbors of `(x, y)` in the original's scan order
/// (NW, N, NE, W, E, SW, S, SE), out-of-bounds slots filled with
/// `PIXEL_OUT_OF_BOUNDS`.
///
/// Contract: same as `pixel_at`, plus `x < width`, `y < height`.
fn neighbors_of(source: &[u32], width: usize, height: usize, x: usize, y: usize) -> [u32; 8] {
    let mut neighbors = [0u32; 8];
    for (slot, &(dx, dy)) in neighbors.iter_mut().zip(NEIGHBOR_OFFSETS.iter()) {
        *slot = pixel_at(source, width, height, x as i32 + dx, y as i32 + dy);
    }
    neighbors
}

/// The most frequent value in `neighbors`; ties break toward the value
/// whose first occurrence is earliest. This mirrors the original's
/// `mostFrequent` exactly: it scans positions in order and replaces the
/// incumbent only on a *strictly* greater frequency.
fn modal_value(neighbors: &[u32; 8]) -> u32 {
    let mut best = neighbors[0];
    let mut best_freq: u8 = 0;
    for &candidate in neighbors.iter() {
        let freq = neighbors.iter().filter(|&&v| v == candidate).count() as u8;
        if freq > best_freq {
            best = candidate;
            best_freq = freq;
        }
    }
    best
}

/// Decide the fate of one pixel: `Some(new_value)` when it is an orphan
/// that gets adopted, `None` when it stays. A pixel is an orphan when
/// fewer than `threshold` of its neighbors share its exact value; it is
/// then adopted to the modal neighbor value — except when that value is
/// `PIXEL_OUT_OF_BOUNDS`, which is never adopted (the original's
/// sentinel guard), or when it equals the pixel's own value already
/// (a draw of the same value, unobservable).
///
/// All reads for the decision come from `source` before any write, so
/// callers control snapshot-vs-in-place purely by which buffer they
/// pass. Contract: `source.len() == width * height`, `x < width`,
/// `y < height`.
fn adoption_for(
    source: &[u32],
    width: usize,
    height: usize,
    x: usize,
    y: usize,
    threshold: u8,
) -> Option<u32> {
    let center = source[y * width + x];
    let neighbors = neighbors_of(source, width, height, x, y);
    let matching = neighbors.iter().filter(|&&v| v == center).count() as u8;
    if matching >= threshold {
        return None;
    }
    let modal = modal_value(&neighbors);
    if modal == PIXEL_OUT_OF_BOUNDS || modal == center {
        return None;
    }
    Some(modal)
}

/// One pass that reads every decision from `source` and writes to
/// `target` (the two must be different buffers of the same geometry).
/// Scan order is column by column (x outer, y inner), matching the
/// original. Returns the number of pixels whose value changed.
fn adopt_pass_snapshot(
    source: &[u32],
    target: &mut [u32],
    width: usize,
    height: usize,
    threshold: u8,
) -> u64 {
    let mut changed: u64 = 0;
    for x in 0..width {
        for y in 0..height {
            if let Some(value) = adoption_for(source, width, height, x, y, threshold) {
                target[y * width + x] = value;
                changed += 1;
            }
        }
    }
    changed
}

/// One pass that decides and writes in the same buffer: a pixel's
/// decision sees the new values of neighbors already scanned in this
/// pass and the old values of the rest. This is the original's behavior
/// for iterations 2 and up, where its read and write buffers alias.
/// Returns the number of pixels whose value changed.
fn adopt_pass_in_place(pixels: &mut [u32], width: usize, height: usize, threshold: u8) -> u64 {
    let mut changed: u64 = 0;
    for x in 0..width {
        for y in 0..height {
            // The decision's reads complete before the write below, so
            // holding no other reference into `pixels` is required.
            if let Some(value) = adoption_for(pixels, width, height, x, y, threshold) {
                pixels[y * width + x] = value;
                changed += 1;
            }
        }
    }
    changed
}

/// Run the filter over `pixels` in place; returns the number of pixels
/// whose value changed across all iterations.
///
/// Iteration 1 decides from a snapshot of the input (the original reads
/// a pristine clone); iterations 2.. run in place (see
/// `adopt_pass_in_place`). The result is a deterministic function of
/// (pixels, width, height, params): same input, same output, every run.
///
/// Contract: `width >= 1`, `height >= 1`, `pixels.len() == width *
/// height`. Violations fail loudly (assert) rather than corrupting a
/// layer.
fn run_adopt_pixels(
    pixels: &mut [u32],
    width: usize,
    height: usize,
    params: AdoptPixelsParams,
) -> u64 {
    assert!(
        width >= 1 && height >= 1,
        "adopt-pixels: empty layer geometry"
    );
    assert!(
        pixels.len() == width * height,
        "adopt-pixels: buffer/geometry size mismatch"
    );
    // Snapshot for pass 1: decisions must see the pre-filter layer.
    // Owner: this stack frame; freed on return.
    let snapshot: Vec<u32> = pixels.to_vec();
    let mut changed = adopt_pass_snapshot(&snapshot, pixels, width, height, params.threshold);
    for _ in 1..params.iterations {
        changed += adopt_pass_in_place(pixels, width, height, params.threshold);
    }
    changed
}

/* ------------------------------------------------------------------ */
/* Thin host wrappers: validate, then delegate to the pure core.       */
/* ------------------------------------------------------------------ */

/// The SDK table captured once in `pluginInit`. The host initializes the
/// plugin exactly once, before any filter runs; `SeqCst` makes the
/// handoff unambiguous. Null until `pluginInit` runs — every filter entry
/// fails closed on null.
static SDK_TABLE: AtomicPtr<VoidSpriteSdk> = AtomicPtr::new(core::ptr::null_mut());

/// Load the host's SDK table, or `None` if `pluginInit` never ran.
/// The table outlives the plugin (host contract), so the reference is
/// `'static` once the null check passes.
fn sdk_table() -> Option<&'static VoidSpriteSdk> {
    let ptr = SDK_TABLE.load(Ordering::SeqCst);
    if ptr.is_null() {
        return None;
    }
    // SAFETY: non-null (checked above); the pointer was stored by
    // `pluginInit` from the host-owned table, which the host guarantees
    // stays valid for the plugin's lifetime.
    Some(unsafe { &*ptr })
}

/// Layer geometry copied out of the host's `VSPLayerInfo`.
struct LayerGeometry {
    kind: i32,
    width: i32,
    height: i32,
}

/// Fetch and validate layer geometry. Returns `None` when the host gives
/// us no info, a non-RGBA layer, or insane dimensions. The info struct is
/// freed with the host's `util_free` on every path (C header contract).
fn layer_geometry(sdk: &VoidSpriteSdk, layer: *mut VspLayer) -> Option<LayerGeometry> {
    let get_info = sdk.layer_get_info?;
    let free_mem = sdk.util_free?;
    // SAFETY: `layer` is non-null (checked by the caller). The host
    // returns either null or a valid 12-byte `VSPLayerInfo`.
    let info_ptr = get_info(layer);
    if info_ptr.is_null() {
        return None;
    }
    // SAFETY: non-null per the check above; the host guarantees a valid
    // struct for exactly one read before we free it.
    let info = unsafe { &*info_ptr };
    let geometry = LayerGeometry {
        kind: info.layer_type,
        width: info.width,
        height: info.height,
    };
    // SAFETY: `info_ptr` came from `layerGetInfo`; freed exactly once here.
    free_mem(info_ptr as *mut c_void);
    if (geometry.kind & VSP_LAYER_RGBA) == 0 {
        return None; // indexed layers hold palette indices, not packed colors
    }
    if geometry.width < 1
        || geometry.height < 1
        || geometry.width > DIM_MAX
        || geometry.height > DIM_MAX
    {
        return None;
    }
    Some(geometry)
}

/// Borrow the layer's live pixel buffer for `pixel_count` pixels.
/// Returns `None` when the host gives us no buffer.
///
/// The `mut_from_ref` allow: the mutable slice is built from the host's
/// raw pixel pointer (whose contract is documented at the SAFETY site
/// below), not from the shared `sdk` reference — clippy cannot see
/// through the FFI boundary, and the sibling plugins carry the same
/// shape.
#[allow(clippy::mut_from_ref)]
fn raw_pixels_mut(
    sdk: &VoidSpriteSdk,
    layer: *mut VspLayer,
    pixel_count: usize,
) -> Option<&mut [u32]> {
    let get_raw = sdk.layer_get_raw_pixel_data?;
    // `pixel_count` was computed from the same validated width/height, so
    // the host's `width * height * 4` byte guarantee covers exactly this
    // many `u32`s.
    let ptr = get_raw(layer);
    if ptr.is_null() {
        return None;
    }
    // SAFETY: non-null (checked); host contract: the pointer covers
    // `width * height * 4` bytes, is `u32`-aligned, and stays valid for
    // the duration of the filter call. No other live Rust reference to
    // this memory exists.
    Some(unsafe { core::slice::from_raw_parts_mut(ptr, pixel_count) })
}

/// Post an error notification; silently drops when the host offers no
/// error reporter (better than crashing the filter over a popup).
fn post_error(sdk: &VoidSpriteSdk, message: &str) {
    let Some(post) = sdk.vsp_post_error_notification else {
        return;
    };
    if let Ok(c_message) = CString::new(message) {
        post(NOTIFY_TITLE.as_ptr() as *const c_char, c_message.as_ptr());
    }
}

/// Post a success notification; silently drops when the host offers no
/// success reporter.
fn post_success(sdk: &VoidSpriteSdk, message: &str) {
    let Some(post) = sdk.vsp_post_success_notification else {
        return;
    };
    if let Ok(c_message) = CString::new(message) {
        post(NOTIFY_TITLE.as_ptr() as *const c_char, c_message.as_ptr());
    }
}

/// The filter callback handed to `registerFilter`. Thin validation shell
/// around the pure `run_adopt_pixels`; every failure mode returns early
/// with the layer untouched (validate → prepare → commit → observe).
///
/// Panic-freedom: no `unwrap`/`expect`, no indexing before validation,
/// checked/saturating arithmetic only, and `Option`s matched explicitly.
/// Under `panic = "abort"` (release) an impossible internal failure
/// aborts instead of unwinding into the host; in test builds the pure
/// core is exercised directly.
extern "C" fn adopt_pixels_filter_entry(layer: *mut VspLayer, filter: *mut VspFilter) {
    let Some(sdk) = sdk_table() else {
        return; // pluginInit never ran: nothing we could even report through
    };
    if layer.is_null() || filter.is_null() {
        return;
    }
    let Some(get_param) = sdk.filter_get_int_value else {
        return;
    };
    // The name pointers are static NUL-terminated byte strings, so they
    // stay valid for the call. Values are clamped by `from_raw`.
    let params = AdoptPixelsParams::from_raw(
        get_param(filter, PARAM_THRESHOLD.as_ptr() as *const c_char),
        get_param(filter, PARAM_ITERATIONS.as_ptr() as *const c_char),
    );
    let Some(geometry) = layer_geometry(sdk, layer) else {
        post_error(sdk, "Adopt Pixels: layer is not RGBA or has bad geometry.");
        return;
    };
    // Width/height are 1..=DIM_MAX: the `as usize` casts cannot truncate.
    let width = geometry.width as usize;
    let height = geometry.height as usize;
    let Some(pixel_count) = width.checked_mul(height) else {
        return; // unreachable given DIM_MAX, but never trust arithmetic
    };
    if pixel_count > PIXEL_COUNT_MAX {
        post_error(sdk, "Adopt Pixels: layer is too large to process safely.");
        return;
    }
    let Some(pixels) = raw_pixels_mut(sdk, layer, pixel_count) else {
        post_error(sdk, "Adopt Pixels: could not access layer pixels.");
        return;
    };
    let adopted = run_adopt_pixels(pixels, width, height, params);
    post_success(sdk, &format!("Adopted {adopted} orphan pixel(s)."));
}

/* ------------------------------------------------------------------ */
/* Exported entry points: the six symbols the host looks up.           */
/* ------------------------------------------------------------------ */

/// Called once by the host at load. Captures the SDK table and registers
/// the filter plus its two dialog parameters. Never panics: every
/// pointer is null-checked, every table entry is `Option`-matched.
///
/// The `not_unsafe_ptr_arg_deref` allow: the host's ABI fixes this entry
/// point's signature (a plain `extern "C" fn`); the one dereference is
/// behind the null check and the host contract documented at the site.
#[allow(clippy::not_unsafe_ptr_arg_deref)]
#[unsafe(no_mangle)]
pub extern "C" fn pluginInit(sdk: *mut VoidSpriteSdk) {
    if sdk.is_null() {
        return;
    }
    SDK_TABLE.store(sdk, Ordering::SeqCst);
    // SAFETY: `sdk` is non-null (checked above). The host passes its own
    // table, valid for the plugin's lifetime, and calls `pluginInit`
    // exactly once before any filter runs.
    let table = unsafe { &*sdk };
    let (Some(register_filter), Some(new_int_param)) =
        (table.register_filter, table.filter_new_int_parameter)
    else {
        return; // host without filter support: nothing to register
    };
    // The callback is a Rust function item and the name/param strings are
    // `'static` byte strings: every pointer handed to the host stays
    // valid for the plugin's lifetime.
    let handle = register_filter(
        FILTER_DISPLAY_NAME.as_ptr() as *const c_char,
        Some(adopt_pixels_filter_entry),
    );
    if handle.is_null() {
        return;
    }
    new_int_param(
        handle,
        PARAM_THRESHOLD.as_ptr() as *const c_char,
        THRESHOLD_MIN,
        THRESHOLD_MAX,
        THRESHOLD_DEFAULT,
    );
    new_int_param(
        handle,
        PARAM_ITERATIONS.as_ptr() as *const c_char,
        ITERATIONS_MIN,
        ITERATIONS_MAX,
        ITERATIONS_DEFAULT,
    );
}

#[unsafe(no_mangle)]
pub extern "C" fn voidspriteSDKVersion() -> c_int {
    VS_SDK_VERSION
}

#[unsafe(no_mangle)]
pub extern "C" fn getPluginName() -> *const c_char {
    PLUGIN_NAME.as_ptr() as *const c_char
}

#[unsafe(no_mangle)]
pub extern "C" fn getPluginVersion() -> *const c_char {
    PLUGIN_VERSION.as_ptr() as *const c_char
}

#[unsafe(no_mangle)]
pub extern "C" fn getPluginDescription() -> *const c_char {
    PLUGIN_DESCRIPTION.as_ptr() as *const c_char
}

#[unsafe(no_mangle)]
pub extern "C" fn getPluginAuthors() -> *const c_char {
    PLUGIN_AUTHORS.as_ptr() as *const c_char
}

/* ------------------------------------------------------------------ */
/* Tests.                                                              */
/* ------------------------------------------------------------------ */

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CStr;
    use std::sync::{Mutex, MutexGuard};

    /// Build a 0xAARRGGBB pixel (the VoidSprite host packing; the core is
    /// packing-agnostic, so synthetic tests use this one).
    const fn rgba(alpha: u8, red: u8, green: u8, blue: u8) -> u32 {
        ((alpha as u32) << 24) | ((red as u32) << 16) | ((green as u32) << 8) | (blue as u32)
    }

    /// Pack in the spec host's (Aseprite) order: R low byte, A high byte.
    /// The parity battery's fixture files carry (r, g, b, a) tuples.
    const fn aseprite_pack(red: u8, green: u8, blue: u8, alpha: u8) -> u32 {
        (red as u32) | ((green as u32) << 8) | ((blue as u32) << 16) | ((alpha as u32) << 24)
    }

    const RED: u32 = rgba(255, 200, 30, 30);
    const BLUE: u32 = rgba(255, 30, 30, 200);
    const GREEN: u32 = rgba(255, 30, 200, 30);

    fn params(threshold: c_int, iterations: c_int) -> AdoptPixelsParams {
        AdoptPixelsParams::from_raw(threshold, iterations)
    }

    #[test]
    fn modal_picks_clear_majority() {
        let neighbors = [RED, BLUE, RED, GREEN, RED, BLUE, GREEN, BLUE];
        assert_eq!(modal_value(&neighbors), RED); // 3 vs 3 vs 2: RED first
        let neighbors = [BLUE, BLUE, RED, GREEN, RED, BLUE, GREEN, BLUE];
        assert_eq!(modal_value(&neighbors), BLUE); // 4 outright
    }

    #[test]
    fn modal_tie_breaks_toward_earliest_first_occurrence() {
        // 3/3/2 split: the value first seen at slot 0 wins.
        let neighbors = [RED, BLUE, RED, BLUE, RED, BLUE, GREEN, GREEN];
        assert_eq!(modal_value(&neighbors), RED);
        // Same multiset, BLUE first: BLUE wins.
        let neighbors = [BLUE, RED, BLUE, RED, BLUE, RED, GREEN, GREEN];
        assert_eq!(modal_value(&neighbors), BLUE);
    }

    #[test]
    fn lone_orphan_is_adopted_to_the_field_color() {
        let mut pixels = vec![RED; 9];
        pixels[4] = BLUE;
        let changed = run_adopt_pixels(&mut pixels, 3, 3, params(1, 1));
        assert_eq!(changed, 1);
        assert_eq!(pixels[4], RED);
    }

    #[test]
    fn corner_orphan_survives_but_edge_orphan_is_adopted() {
        // Corner: 5 of 8 neighbor slots are out of bounds, so the modal
        // neighbor value is the never-adopted sentinel.
        let mut pixels = vec![RED; 9];
        pixels[0] = BLUE;
        let changed = run_adopt_pixels(&mut pixels, 3, 3, params(1, 1));
        assert_eq!(changed, 0);
        assert_eq!(pixels[0], BLUE);
        // Top edge (not corner): 5 in-layer neighbors vs 3 out of bounds,
        // so the field color is the mode and the orphan is adopted.
        let mut pixels = vec![RED; 9];
        pixels[1] = BLUE;
        let changed = run_adopt_pixels(&mut pixels, 3, 3, params(1, 1));
        assert_eq!(changed, 1);
        assert_eq!(pixels[1], RED);
    }

    #[test]
    fn sentinel_colored_field_never_adopts_into_itself() {
        // A field of 0xFFFFFFFF (opaque white in both packings): the
        // modal neighbor value is the sentinel, so the orphan survives.
        let mut pixels = vec![PIXEL_OUT_OF_BOUNDS; 9];
        pixels[4] = BLUE;
        let changed = run_adopt_pixels(&mut pixels, 3, 3, params(1, 1));
        assert_eq!(changed, 0);
        assert_eq!(pixels[4], BLUE);
    }

    #[test]
    fn threshold_decides_whether_a_block_is_orphaned() {
        // 2x2 BLUE block in a 4x4 RED field: each block pixel has exactly
        // 3 same-color neighbors.
        let build = || {
            let mut pixels = vec![RED; 16];
            for y in 1..=2 {
                for x in 1..=2 {
                    pixels[y * 4 + x] = BLUE;
                }
            }
            pixels
        };
        let mut pixels = build();
        let changed = run_adopt_pixels(&mut pixels, 4, 4, params(1, 1));
        assert_eq!(changed, 0); // 3 >= 1: the block is structure
        let mut pixels = build();
        let changed = run_adopt_pixels(&mut pixels, 4, 4, params(5, 1));
        assert_eq!(changed, 4); // 3 < 5: every block pixel is adopted
        assert!(pixels.iter().all(|&p| p == RED));
    }

    #[test]
    fn params_clamp_host_values_into_range() {
        assert_eq!(
            params(0, 0),
            AdoptPixelsParams {
                threshold: 1,
                iterations: 1
            }
        );
        assert_eq!(
            params(99, 99),
            AdoptPixelsParams {
                threshold: 5,
                iterations: 10
            }
        );
        assert_eq!(
            params(-3, -1),
            AdoptPixelsParams {
                threshold: 1,
                iterations: 1
            }
        );
        assert_eq!(
            params(3, 4),
            AdoptPixelsParams {
                threshold: 3,
                iterations: 4
            }
        );
    }

    #[test]
    #[should_panic(expected = "buffer/geometry size mismatch")]
    fn core_rejects_mismatched_buffer() {
        let mut pixels = vec![RED; 8];
        run_adopt_pixels(&mut pixels, 3, 3, params(1, 1));
    }

    #[test]
    #[should_panic(expected = "empty layer geometry")]
    fn core_rejects_empty_geometry() {
        let mut pixels: Vec<u32> = Vec::new();
        run_adopt_pixels(&mut pixels, 0, 3, params(1, 1));
    }

    /* ---- Parity battery: the original under Aseprite vs this core -- */
    /* Fixtures were generated deterministically and their `.out.txt`   */
    /* halves produced by running the unmodified AdoptPixels.lua under */
    /* Aseprite 1.3.18.6 (oracle twin-run byte-identical).              */

    const FIXTURES: [&str; 19] = [
        "orphan-basic",
        "orphan-basic-i3",
        "block-t1",
        "block-t5",
        "checker-t5",
        "stripes-t3",
        "edge-orphans",
        "tiny-1x1",
        "tiny-2x2",
        "white-guard",
        "tie-break-a",
        "tie-break-b",
        "multi-iter-i1",
        "multi-iter-i2",
        "multi-iter-i3",
        "multi-iter-i10",
        "alpha-variants",
        "empty-field",
        "inplace-witness",
    ];

    fn fixture_text(name: &str, kind: &str) -> &'static str {
        // One match arm per fixture keeps every include_str! path literal.
        match (name, kind) {
            ("orphan-basic", "in") => include_str!("../tests/fixtures/orphan-basic.in.txt"),
            ("orphan-basic", "out") => include_str!("../tests/fixtures/orphan-basic.out.txt"),
            ("orphan-basic-i3", "in") => include_str!("../tests/fixtures/orphan-basic-i3.in.txt"),
            ("orphan-basic-i3", "out") => {
                include_str!("../tests/fixtures/orphan-basic-i3.out.txt")
            }
            ("block-t1", "in") => include_str!("../tests/fixtures/block-t1.in.txt"),
            ("block-t1", "out") => include_str!("../tests/fixtures/block-t1.out.txt"),
            ("block-t5", "in") => include_str!("../tests/fixtures/block-t5.in.txt"),
            ("block-t5", "out") => include_str!("../tests/fixtures/block-t5.out.txt"),
            ("checker-t5", "in") => include_str!("../tests/fixtures/checker-t5.in.txt"),
            ("checker-t5", "out") => include_str!("../tests/fixtures/checker-t5.out.txt"),
            ("stripes-t3", "in") => include_str!("../tests/fixtures/stripes-t3.in.txt"),
            ("stripes-t3", "out") => include_str!("../tests/fixtures/stripes-t3.out.txt"),
            ("edge-orphans", "in") => include_str!("../tests/fixtures/edge-orphans.in.txt"),
            ("edge-orphans", "out") => include_str!("../tests/fixtures/edge-orphans.out.txt"),
            ("tiny-1x1", "in") => include_str!("../tests/fixtures/tiny-1x1.in.txt"),
            ("tiny-1x1", "out") => include_str!("../tests/fixtures/tiny-1x1.out.txt"),
            ("tiny-2x2", "in") => include_str!("../tests/fixtures/tiny-2x2.in.txt"),
            ("tiny-2x2", "out") => include_str!("../tests/fixtures/tiny-2x2.out.txt"),
            ("white-guard", "in") => include_str!("../tests/fixtures/white-guard.in.txt"),
            ("white-guard", "out") => include_str!("../tests/fixtures/white-guard.out.txt"),
            ("tie-break-a", "in") => include_str!("../tests/fixtures/tie-break-a.in.txt"),
            ("tie-break-a", "out") => include_str!("../tests/fixtures/tie-break-a.out.txt"),
            ("tie-break-b", "in") => include_str!("../tests/fixtures/tie-break-b.in.txt"),
            ("tie-break-b", "out") => include_str!("../tests/fixtures/tie-break-b.out.txt"),
            ("multi-iter-i1", "in") => include_str!("../tests/fixtures/multi-iter-i1.in.txt"),
            ("multi-iter-i1", "out") => include_str!("../tests/fixtures/multi-iter-i1.out.txt"),
            ("multi-iter-i2", "in") => include_str!("../tests/fixtures/multi-iter-i2.in.txt"),
            ("multi-iter-i2", "out") => include_str!("../tests/fixtures/multi-iter-i2.out.txt"),
            ("multi-iter-i3", "in") => include_str!("../tests/fixtures/multi-iter-i3.in.txt"),
            ("multi-iter-i3", "out") => include_str!("../tests/fixtures/multi-iter-i3.out.txt"),
            ("multi-iter-i10", "in") => include_str!("../tests/fixtures/multi-iter-i10.in.txt"),
            ("multi-iter-i10", "out") => include_str!("../tests/fixtures/multi-iter-i10.out.txt"),
            ("alpha-variants", "in") => include_str!("../tests/fixtures/alpha-variants.in.txt"),
            ("alpha-variants", "out") => {
                include_str!("../tests/fixtures/alpha-variants.out.txt")
            }
            ("empty-field", "in") => include_str!("../tests/fixtures/empty-field.in.txt"),
            ("empty-field", "out") => include_str!("../tests/fixtures/empty-field.out.txt"),
            ("inplace-witness", "in") => include_str!("../tests/fixtures/inplace-witness.in.txt"),
            ("inplace-witness", "out") => {
                include_str!("../tests/fixtures/inplace-witness.out.txt")
            }
            _ => unreachable!("fixture name not in the battery"),
        }
    }

    /// Parse a pixel body: one `r g b a` line per pixel, packed in the
    /// spec host's order.
    fn parse_pixels(lines: &mut std::str::Lines<'_>, count: usize) -> Vec<u32> {
        let mut pixels = Vec::with_capacity(count);
        for _ in 0..count {
            let line = lines.next().expect("fixture pixel line");
            let mut fields = line.split_whitespace();
            let mut channel = || {
                fields
                    .next()
                    .expect("fixture channel")
                    .parse::<u8>()
                    .expect("fixture channel value")
            };
            pixels.push(aseprite_pack(channel(), channel(), channel(), channel()));
        }
        pixels
    }

    fn parse_fixture(name: &str) -> (usize, usize, AdoptPixelsParams, Vec<u32>, Vec<u32>) {
        let input = fixture_text(name, "in");
        let mut lines = input.lines();
        let header: Vec<i32> = lines
            .next()
            .expect("fixture header")
            .split_whitespace()
            .map(|f| f.parse().expect("fixture header value"))
            .collect();
        let (width, height) = (header[0] as usize, header[1] as usize);
        let fixture_params = AdoptPixelsParams::from_raw(header[2], header[3]);
        let input_pixels = parse_pixels(&mut lines, width * height);

        let output = fixture_text(name, "out");
        let mut lines = output.lines();
        let header: Vec<usize> = lines
            .next()
            .expect("oracle header")
            .split_whitespace()
            .map(|f| f.parse().expect("oracle header value"))
            .collect();
        assert_eq!((header[0], header[1]), (width, height), "{name}: geometry");
        let expected = parse_pixels(&mut lines, width * height);
        (width, height, fixture_params, input_pixels, expected)
    }

    #[test]
    fn parity_battery_matches_the_original_pixel_exactly() {
        for name in FIXTURES {
            let (width, height, fixture_params, input, expected) = parse_fixture(name);
            let mut run_once = input.clone();
            run_adopt_pixels(&mut run_once, width, height, fixture_params);
            assert_eq!(
                run_once, expected,
                "{name}: output differs from the original"
            );
            // D-1397 determinism: a second run from the same input is
            // byte-identical to the first.
            let mut run_twice = input;
            run_adopt_pixels(&mut run_twice, width, height, fixture_params);
            assert_eq!(run_twice, run_once, "{name}: twin run diverged");
        }
    }

    #[test]
    fn inplace_witness_pass_two_sees_earlier_writes() {
        // The witness pattern (5x5, threshold 3, iterations 2) separates
        // the original's in-place later passes from a second snapshot
        // pass: the oracle output carries C at (4, 2) and (2, 4), where
        // snapshot semantics would leave B and A respectively.
        let (width, height, fixture_params, input, expected) = parse_fixture("inplace-witness");
        let mut pixels = input;
        run_adopt_pixels(&mut pixels, width, height, fixture_params);
        assert_eq!(pixels, expected);
        let c = aseprite_pack(30, 200, 30, 255);
        assert_eq!(pixels[2 * width + 4], c, "witness pixel (4, 2)");
        assert_eq!(pixels[4 * width + 2], c, "witness pixel (2, 4)");
    }

    /* ---- Fake host: exercises the real `extern "C"` entry points ---- */
    /* ---- without VoidSprite. Test-only; never shipped.            ---- */

    /// A stand-in for the host's `VSPLayer`: the fake SDK stubs cast the
    /// opaque pointer back to this.
    struct FakeLayer {
        layer_type: i32,
        width: i32,
        height: i32,
        pixels: Vec<u32>,
    }

    struct FakeHostState {
        filter_name: String,
        filter_callback: FilterCallback,
        int_params: Vec<(String, i32, i32, i32)>,
        threshold: i32,
        iterations: i32,
        success: Vec<(String, String)>,
        errors: Vec<(String, String)>,
    }

    impl FakeHostState {
        const fn new() -> Self {
            Self {
                filter_name: String::new(),
                filter_callback: None,
                int_params: Vec::new(),
                threshold: 0,
                iterations: 0,
                success: Vec::new(),
                errors: Vec::new(),
            }
        }
    }

    static FAKE_HOST: Mutex<FakeHostState> = Mutex::new(FakeHostState::new());

    fn fake_host() -> MutexGuard<'static, FakeHostState> {
        FAKE_HOST.lock().expect("fake host mutex poisoned")
    }

    fn cstr_to_string(ptr: *const c_char) -> String {
        if ptr.is_null() {
            return String::new();
        }
        // SAFETY: test-only; pointers come from static NUL-terminated
        // strings or from `CString`s alive for the call.
        unsafe { CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned()
    }

    extern "C" fn fake_register_filter(
        name: *const c_char,
        callback: FilterCallback,
    ) -> *mut VspFilter {
        let mut host = fake_host();
        host.filter_name = cstr_to_string(name);
        host.filter_callback = callback;
        core::ptr::dangling_mut::<VspFilter>()
    }

    extern "C" fn fake_new_int_param(
        _filter: *mut VspFilter,
        name: *const c_char,
        min: c_int,
        max: c_int,
        default: c_int,
    ) {
        fake_host()
            .int_params
            .push((cstr_to_string(name), min, max, default));
    }

    extern "C" fn fake_get_int_value(_filter: *mut VspFilter, name: *const c_char) -> c_int {
        let host = fake_host();
        match cstr_to_string(name).as_str() {
            "orphan threshold" => host.threshold,
            "denoise iterations" => host.iterations,
            _ => 0,
        }
    }

    extern "C" fn fake_layer_get_info(layer: *mut VspLayer) -> *mut VspLayerInfo {
        if layer.is_null() {
            return core::ptr::null_mut();
        }
        // SAFETY: test-only; `layer` is a `FakeLayer` box leaked by the test.
        let fake = unsafe { &*(layer as *const FakeLayer) };
        Box::into_raw(Box::new(VspLayerInfo {
            layer_type: fake.layer_type,
            width: fake.width,
            height: fake.height,
        }))
    }

    extern "C" fn fake_util_free(ptr: *mut c_void) {
        if !ptr.is_null() {
            // SAFETY: every pointer freed here came from
            // `fake_layer_get_info`'s `Box::into_raw`; freed exactly once.
            unsafe {
                drop(Box::from_raw(ptr as *mut VspLayerInfo));
            }
        }
    }

    extern "C" fn fake_get_raw(layer: *mut VspLayer) -> *mut u32 {
        if layer.is_null() {
            return core::ptr::null_mut();
        }
        // SAFETY: test-only; `layer` is a leaked `FakeLayer` whose `pixels`
        // outlives the filter call.
        unsafe { (*(layer as *mut FakeLayer)).pixels.as_mut_ptr() }
    }

    extern "C" fn fake_post_success(title: *const c_char, message: *const c_char) {
        fake_host()
            .success
            .push((cstr_to_string(title), cstr_to_string(message)));
    }

    extern "C" fn fake_post_error(title: *const c_char, message: *const c_char) {
        fake_host()
            .errors
            .push((cstr_to_string(title), cstr_to_string(message)));
    }

    /// A `VoidSpriteSdk` wired to the fake stubs; every unused entry is
    /// `None`, which also proves the plugin fails closed on null entries.
    fn fake_sdk_table() -> VoidSpriteSdk {
        VoidSpriteSdk {
            util_fopen_utf8: None,
            register_filter: Some(fake_register_filter),
            register_layer_importer: None,
            register_layer_exporter: None,
            layer_alloc_new: None,
            layer_free: None,
            layer_get_info: Some(fake_layer_get_info),
            layer_set_pixel: None,
            layer_get_pixel: None,
            layer_get_raw_pixel_data: Some(fake_get_raw),
            filter_new_bool_parameter: None,
            filter_new_int_parameter: Some(fake_new_int_param),
            filter_new_double_parameter: None,
            filter_new_double_range_parameter: None,
            filter_get_double_value: None,
            filter_get_int_value: Some(fake_get_int_value),
            filter_get_range_value1: None,
            filter_get_range_value2: None,
            filter_get_bool_value: None,
            util_free: Some(fake_util_free),
            editor_get_active_color: None,
            editor_get_num_layers: None,
            editor_get_layer: None,
            editor_get_active_layer: None,
            register_brush: None,
            editor_set_pixel: None,
            vsp_post_notification: None,
            vsp_post_success_notification: Some(fake_post_success),
            vsp_post_error_notification: Some(fake_post_error),
            editor_undo_push_layer_state: None,
            register_editor_action: None,
            editor_flatten_image: None,
            editor_flatten_frame: None,
            editor_get_num_frames: None,
            editor_get_active_frame_index: None,
            vsp_get_localized_string: None,
        }
    }

    #[test]
    fn ffi_filter_end_to_end_through_fake_host() {
        *fake_host() = FakeHostState::new();
        // Leak the fake table; `pluginInit` stores the pointer globally,
        // exactly as the real host's table outlives the plugin.
        let table = Box::leak(Box::new(fake_sdk_table()));
        pluginInit(table as *mut VoidSpriteSdk);

        // Registration: right display name, right callback, two params
        // with the declared ranges and defaults.
        let callback = {
            let host = fake_host();
            assert_eq!(host.filter_name, "Adopt Pixels: adopt orphan pixels");
            assert_eq!(host.int_params.len(), 2);
            assert!(
                host.int_params
                    .contains(&("orphan threshold".to_string(), 1, 5, 1))
            );
            assert!(
                host.int_params
                    .contains(&("denoise iterations".to_string(), 1, 10, 1))
            );
            host.filter_callback.expect("filter callback registered")
        };

        // Param values the fake dialog returns for this run.
        {
            let mut host = fake_host();
            host.threshold = 1;
            host.iterations = 1;
        }

        // 3x3 RGBA layer with one orphan in the center: adopted to the
        // field color by the real extern "C" callback.
        let mut layer = FakeLayer {
            layer_type: VSP_LAYER_RGBA,
            width: 3,
            height: 3,
            pixels: vec![RED; 9],
        };
        layer.pixels[4] = BLUE;
        let layer_ptr = Box::into_raw(Box::new(layer)) as *mut VspLayer;

        callback(layer_ptr, core::ptr::dangling_mut::<VspFilter>());

        // SAFETY: reclaim the box to inspect the pixels and free it.
        let layer = unsafe { Box::from_raw(layer_ptr as *mut FakeLayer) };
        assert_eq!(layer.pixels[4], RED);
        {
            let host = fake_host();
            assert!(host.errors.is_empty());
            assert_eq!(host.success.len(), 1);
            assert_eq!(host.success[0].0, "Adopt Pixels");
            assert!(host.success[0].1.contains("1 orphan pixel"));
        }

        // Non-RGBA layer: refused with an error, pixels untouched.
        {
            let mut host = fake_host();
            host.success.clear();
            host.errors.clear();
        }
        let layer = FakeLayer {
            layer_type: 0x02, // VSP_LAYER_INDEXED: palette indices, not colors
            width: 3,
            height: 3,
            pixels: vec![BLUE; 9],
        };
        let before = layer.pixels.clone();
        let layer_ptr = Box::into_raw(Box::new(layer)) as *mut VspLayer;
        callback(layer_ptr, core::ptr::dangling_mut::<VspFilter>());
        // SAFETY: reclaim the box to inspect the pixels and free it.
        let layer = unsafe { Box::from_raw(layer_ptr as *mut FakeLayer) };
        assert_eq!(layer.pixels, before);
        {
            let host = fake_host();
            assert!(host.success.is_empty());
            assert_eq!(host.errors.len(), 1);
        }

        // Leave the global as we found it (null = uninitialized).
        SDK_TABLE.store(core::ptr::null_mut(), Ordering::SeqCst);
    }
}
