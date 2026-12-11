//! Frame-boundary 64-bit SoA scene extraction (`Extract`) for `NV_NATIVE_RENDERER=1`.
//!
//! Replaces main-thread per-draw Gamebryo setup (`set_world_view_constants`, `eye_pos`, `lights`,
//! `set_shader_constants`, `NiDX9RenderState` setters, and `Chunk::push`) with a flat SoA
//! [`d3d9_stream::scene::ExtractedScene`] pushed to `d3d9-stream` as `Cmd::NativeScene`.
//! Cold draws run through the reference path once while tagging `CaptureNext` + `UpdateDynamic`
//! so the render thread snapshots the exact resolved `DrawPacket` and register banks. Unrecognized
//! shaders, hooks (`HOOKED_DRAW_SET` / non-direct families), particles, and unpacked geometry bail
//! out cleanly in exact stream order.

use crate::shader::layout::{NiDX9Renderer, NiGeometry, NiGeometryData, NiProperty, RenderPass};
use d3d9_stream::scene::{
    DynamicBindings, ExtractedScene, FrameSceneData, SceneOp, DRAW_ALPHA, DRAW_DIR_LIGHT0,
    DRAW_HAS_TRANSFORM, DRAW_PASS_244, DRAW_PASS_FC, DRAW_STATIC_OPAQUE, NONE_REG, SUN_COLOR_VALID,
    SUN_DIR_VALID,
};
use engine_core::native_renderer::{self, BailoutReason};
use engine_core::ptr::Ptr;
use engine_core::typed::FamilyId;
use engine_core::{typed_call, Engine};
use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::Instant;

/// Families that must be direct (not hooked or disabled) for the native renderer to run.
const REQUIRED_FAMILIES: &[FamilyId] = &[
    crate::shader::FAMILY,
    crate::draw::FAMILY,
    crate::render::FAMILY,
    crate::dispatch::FAMILY,
];

/// Hooked draw-set addresses checked before activating the native renderer on a frame.
const HOOKED_DRAW_SET: &[u32] = &[0x00b5_4090];

/// `NiDX9Renderer` singleton (`011f4748`), camera origin (`011f474c`), and eye (`011fa2a0`).
const RENDERER_SINGLETON: u32 = 0x011f_4748;
const CAMERA_ORIGIN: u32 = 0x011f_474c;
const EYE_POSITION: u32 = 0x011f_a2a0;
const FOG_PARAMETERS: u32 = 0x011f_a280;
const FOG_COLOUR: u32 = 0x011f_a290;
const FOG_FAR_DEFAULT: u32 = 0x010a_d6e0;
const GAME_TIMES: u32 = 0x011f_940c;
const HDR_LIGHT_SCALE: u32 = 0x011f_9184;
const EXTRA_LIGHT_SCALE: u32 = 0x011f_9190;
const CURRENT_SHADER: u32 = 0x011f_fe2c;
const NULL_BOUND: u32 = 0x011f_4288;

/// Static constant buffer addresses recognized in `NiD3DShaderConstantMap` uploads.
const ADDR_EYE_VECTOR: u32 = 0x011f_d894;
const ADDR_EYE_DIRECTION: u32 = 0x011f_d8a4;
const ADDR_SHADOW_PROJECTION: u32 = 0x011f_d968;
const ADDR_LIGHT_VECTORS: u32 = 0x011f_d9a8;
const ADDR_AMBIENT_ROW: u32 = 0x011f_a0c0;
const ADDR_LIGHT_COLOURS: u32 = 0x011f_a0d0;
const ADDR_L30_AMBIENT: u32 = 0x0120_1b30;
const ADDR_L30_EYE: u32 = 0x0120_1360;
const ADDR_L30_FOG: u32 = 0x0120_1bc0;
const ADDR_NL_FOG: u32 = 0x0120_2148;
const ADDR_SKY_EYE: u32 = 0x011f_f8c8;
const HDR_FLAG: u32 = 0x011f_941e;
const NO_EXTRA_LIGHT_SCALE: u32 = 0x011f_9427;
const PASS_230_FADE_RUNNING: u32 = 0x011f_94aa;
const PASS_230_START_TIME: u32 = 0x011f_94ac;
const PASS_230_DURATION: u32 = 0x011a_d838;
const PASS_230_TO_X: u32 = 0x011f_962c;
const PASS_230_TO_Y: u32 = 0x011f_9630;

/// Shader vtable slots checked for `ShadowLightShader` compatibility.
const SLOT_GEOMETRY_A: u32 = 0x78;
const SLOT_GEOMETRY_B: u32 = 0x7c;
const SLOT_GEOMETRY_DONE: u32 = 0x8c;
const SLOT_DRAW: u32 = 0x6c;
const SLOT_RENDER_IMMEDIATE: u32 = 0xe0;
const SLOT_BEGIN_PASS: u32 = 0xf0;
const SHADOW_LIGHT_BEGIN_PASS: u32 = 0x00b7_af80;
const SHADOW_LIGHT_GEOM_A: u32 = 0x00b7_d200;
const SHADOW_LIGHT_GEOM_B: u32 = 0x00b7_dab0;
const SHADOW_LIGHT_GEOM_DONE: u32 = 0x00b7_c320;
const STANDARD_PREPARE_STREAMS: u32 = 0x00e8_12f0;
const TRI_SHAPE_RENDER_IMMEDIATE: u32 = 0x00a7_4600;
const TRI_STRIPS_RENDER_IMMEDIATE: u32 = 0x00a7_1d70;

/// Maximum cached templates before clearing to bound host memory on long sessions.
const MAX_CACHED_TEMPLATES: usize = 32_768;

/// Fast FxHash-style word-wise hasher for integer draw keys.
#[derive(Default)]
struct FastHash(u64);

const FX_SEED: u64 = 0x517c_c1b7_2722_0a95;

impl FastHash {
    #[inline(always)]
    fn add_word(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(FX_SEED);
    }
}

impl Hasher for FastHash {
    #[inline(always)]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline(always)]
    fn write_u32(&mut self, i: u32) {
        self.add_word(u64::from(i));
    }

    #[inline(always)]
    fn write_u64(&mut self, i: u64) {
        self.add_word(i);
    }

    #[inline(always)]
    fn write_usize(&mut self, i: usize) {
        self.add_word(i as u64);
    }

    #[inline]
    fn write(&mut self, mut bytes: &[u8]) {
        while bytes.len() >= 8 {
            self.add_word(u64::from_ne_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            ]));
            bytes = &bytes[8..];
        }
        if bytes.len() >= 4 {
            self.add_word(u64::from(u32::from_ne_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3],
            ])));
            bytes = &bytes[4..];
        }
        for &b in bytes {
            self.add_word(u64::from(b));
        }
    }
}

type FastMap<K, V> = HashMap<K, V, BuildHasherDefault<FastHash>>;

#[derive(Clone, Copy)]
struct SunInfo {
    light_ptr: u32,
    dir: [f32; 3],
    diffuse: [f32; 3],
    ambient: [f32; 3],
}

/// Lookup key identifying a draw's static shader/geometry/order identity.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct DrawKey {
    geometry: u32,
    pass_type: u32,
    shader: u32,
    order_flags: u32,
}

/// Cached validity signature for a previously captured draw template.
#[derive(Clone, Copy)]
struct CachedDraw {
    template_id: u32,
    destroy_gen: u64,
    model_data: u32,
    buffer_data: u32,
    shader_prop: u32,
    prop_flags: u32,
    prop_flags2: u32,
    alpha_bits: u32,
    fade_bits: u32,
    prop_word_30: u32,
    prop_dist_34: u32,
    tex_sig: u64,
    extra_sig: u64,
    alpha_prop_flags: u16,
    alpha_test_ref: u8,
    hdr_bits: u32,
    light_sig: u64,
    base_sun_diffuse: [f32; 3],
    base_sun_ambient: [f32; 3],
    has_dynamic_ambient: bool,
    has_dynamic_diffuse: bool,
    sort_bucket_key: u64,
    draw_flags: u8,
}

#[derive(Default)]
struct ShaderStat {
    draws: u64,
    hits: u64,
    misses: u64,
    bailouts: u64,
    ns: u64,
}

#[derive(Clone, Copy, Default)]
struct FrameGlobals {
    hdr_on: bool,
    no_extra: bool,
    extra_light_scale: f32,
    hdr_light_scale_bits: u32,
    hdr_extra_mix_bits: u32,
    pass_230_steady: bool,
}

fn snapshot_globals(e: &Engine) -> FrameGlobals {
    let hdr_on = e.global::<u8>(HDR_FLAG) != 0;
    let no_extra = e.global::<u8>(NO_EXTRA_LIGHT_SCALE) != 0;
    let extra_bits = e.global::<u32>(EXTRA_LIGHT_SCALE);
    let hdr_bits = e.global::<u32>(HDR_LIGHT_SCALE);
    let pass_230_steady = if e.global::<u8>(PASS_230_FADE_RUNNING) == 0 {
        let elapsed = f64::from(e.global::<f32>(GAME_TIMES) - e.global::<f32>(PASS_230_START_TIME));
        let scale = f64::from(e.global::<f32>(PASS_230_DURATION)) * 5.0;
        scale > 0.0 && elapsed >= scale
    } else {
        false
    };
    FrameGlobals {
        hdr_on,
        no_extra,
        extra_light_scale: f32::from_bits(extra_bits),
        hdr_light_scale_bits: hdr_bits,
        hdr_extra_mix_bits: hdr_bits.wrapping_mul(31).wrapping_add(extra_bits),
        pass_230_steady,
    }
}

struct ExtractState {
    active: bool,
    clip_state: u8,
    decal_state: u8,
    sun_light_ptr: u32,
    cached_sun: Option<SunInfo>,
    globals: FrameGlobals,
    /// Per-frame cache of `(shader_vtable, geometry_vtable) -> eligible` (cleared each frame so
    /// dynamically installed hooks are always respected without 6 `slot_target` calls per draw).
    eligible_vtables: FastMap<(u32, u32), bool>,
    captured_dyn: DynamicBindings,
    next_template_id: u32,
    last_destroy_gen: u64,
    cache: FastMap<DrawKey, CachedDraw>,
    batch: ExtractedScene,
    encode_buf: Vec<u8>,
    frame_count: u64,
    frame_items: u64,
    stats_by_vtable: FastMap<u32, ShaderStat>,
    bail_by_pair: FastMap<(u32, u32), u64>,
    miss_reasons: [u64; 6], // 0=first, 1=destroy_gen, 2=hdr, 3=light, 4=prop, 5=data/buf
}

impl Default for ExtractState {
    fn default() -> Self {
        Self {
            active: false,
            clip_state: 1,
            decal_state: 0,
            sun_light_ptr: 0,
            cached_sun: None,
            globals: FrameGlobals::default(),
            eligible_vtables: FastMap::default(),
            captured_dyn: DynamicBindings::default(),
            next_template_id: 1,
            last_destroy_gen: 0,
            cache: FastMap::default(),
            batch: ExtractedScene::with_capacity(1024),
            encode_buf: Vec::with_capacity(128 * 1024),
            frame_count: 0,
            frame_items: 0,
            stats_by_vtable: FastMap::default(),
            bail_by_pair: FastMap::default(),
            miss_reasons: [0; 6],
        }
    }
}

static CAPTURING: AtomicBool = AtomicBool::new(false);

/// Fast check read by `constants::set_shader_constants` during cold-draw capture.
#[inline(always)]
pub(crate) fn is_capturing() -> bool {
    CAPTURING.load(Ordering::Relaxed)
}

/// Records an enabled constant-map upload observed during a cold-draw reference pass.
pub(crate) fn note_constant_upload(program_type: u32, register: u32, data: u32, count: u32) {
    let Ok(reg) = u16::try_from(register) else {
        return;
    };
    if reg >= 256 || count == 0 {
        return;
    }
    let is_pixel = program_type == 2;
    STATE.with(|s| {
        let out = &mut s.borrow_mut().captured_dyn;
        match (data, is_pixel) {
            (ADDR_EYE_VECTOR | ADDR_L30_EYE | ADDR_SKY_EYE, false) => out.eye_vs_reg = reg,
            (ADDR_EYE_VECTOR | ADDR_L30_EYE | ADDR_SKY_EYE, true) => out.eye_ps_reg = reg,
            (ADDR_EYE_DIRECTION, false) => out.eye_dir_vs_reg = reg,
            (ADDR_EYE_DIRECTION, true) => out.eye_dir_ps_reg = reg,
            (ADDR_SHADOW_PROJECTION, false) if count >= 4 => out.shadow_proj_vs_reg = reg,
            (ADDR_LIGHT_VECTORS, false) => out.light0_dir_vs_reg = reg,
            (ADDR_LIGHT_VECTORS, true) => out.light0_dir_ps_reg = reg,
            (ADDR_LIGHT_COLOURS, true) => out.light0_col_ps_reg = reg,
            (ADDR_AMBIENT_ROW | ADDR_L30_AMBIENT, true) => out.ambient_ps_reg = reg,
            // Do not map `ADDR_FOG_COLOURS` (`011fd9b8`, copied from `011a9bd0`) or
            // `ADDR_LAND_FOG_*` (`011fd924`/`011fd934`, zeroed when `land_values` is disabled)
            // to `frame.fog_color` / `frame.fog_params`: overwriting zeroed registers brightens
            // interior walls.
            (FOG_PARAMETERS | ADDR_L30_FOG | ADDR_NL_FOG, false) => out.fog_vs_reg = reg,
            (FOG_PARAMETERS | ADDR_L30_FOG | ADDR_NL_FOG, true) => out.fog_ps_reg = reg,
            (FOG_COLOUR, false) => out.fog_col_vs_reg = reg,
            (FOG_COLOUR, true) => out.fog_col_ps_reg = reg,
            (GAME_TIMES, false) => out.time_vs_reg = reg,
            (GAME_TIMES, true) => out.time_ps_reg = reg,
            _ => {}
        }
    });
}

thread_local! {
    static STATE: RefCell<ExtractState> = RefCell::new(ExtractState::default());
}

#[inline(always)]
fn stats_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("NV_NATIVE_RENDERER_STATS")
            .ok()
            .is_some_and(|v| matches!(v.trim(), "1" | "on" | "true"))
    })
}

/// Returns true while the current world draw is inside an active native extraction scope.
#[inline(always)]
pub fn is_active() -> bool {
    if !native_renderer::wanted() {
        return false;
    }
    STATE.with(|s| s.borrow().active)
}

/// Begins a native extraction scope at the start of `world_draw_first` (after camera setup).
pub fn begin_world_first(e: &mut Engine, render_mode: u32) {
    if !native_renderer::wanted() {
        return;
    }
    if render_mode != 0 {
        native_renderer::record_bailout(BailoutReason::NonZeroRenderMode(render_mode));
        set_active(false);
        return;
    }
    match native_renderer::check_frame(e, REQUIRED_FAMILIES, HOOKED_DRAW_SET, false) {
        Ok(()) => {}
        Err(reason) => {
            native_renderer::record_bailout(reason);
            set_active(false);
            return;
        }
    }
    let frame = snapshot_frame(e);
    let globals = snapshot_globals(e);
    let cur_gen = native_renderer::destroy_gen();
    let need_invalidate = STATE.with(|s| {
        let mut st = s.borrow_mut();
        let overflow = st.cache.len() > MAX_CACHED_TEMPLATES;
        if overflow || st.last_destroy_gen != cur_gen {
            st.cache.clear();
            st.last_destroy_gen = cur_gen;
        }
        st.active = true;
        st.clip_state = 1;
        st.decal_state = 0;
        st.sun_light_ptr = 0;
        st.cached_sun = None;
        st.globals = globals;
        st.eligible_vtables.clear();
        st.batch.clear();
        st.batch.frame = frame;
        st.frame_count += 1;
        st.frame_items = 0;
        overflow
    });
    if need_invalidate {
        submit_op(e, &SceneOp::InvalidateTemplates);
    }
}

/// Refreshes frame constants at the start of `world_draw_second` (preserving the active scope).
pub fn resume_world_second(e: &mut Engine) {
    if !native_renderer::wanted() {
        return;
    }
    let was_active = STATE.with(|s| s.borrow().active);
    if !was_active {
        return;
    }
    let frame = snapshot_frame(e);
    let globals = snapshot_globals(e);
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.batch.frame = frame;
        st.globals = globals;
        st.cached_sun = None;
    });
}

/// Ends the active extraction scope at the end of `world_draw_second`, flushing pending draws.
pub fn end_world(e: &mut Engine) {
    if !native_renderer::wanted() {
        return;
    }
    flush(e);
    let (frame_items, report) = STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.active = false;
        let items = st.frame_items;
        let report = if stats_on() && st.frame_count > 0 && st.frame_count % 300 == 0 {
            let mut rows: Vec<(u32, u64, u64, u64, u64, u64)> = st
                .stats_by_vtable
                .iter()
                .map(|(&vt, v)| (vt, v.draws, v.hits, v.misses, v.bailouts, v.ns))
                .collect();
            rows.sort_by_key(|a| std::cmp::Reverse(a.5));
            let mut pairs: Vec<((u32, u32), u64)> =
                st.bail_by_pair.iter().map(|(&k, &v)| (k, v)).collect();
            pairs.sort_by_key(|a| std::cmp::Reverse(a.1));
            pairs.truncate(10);
            let miss = st.miss_reasons;
            st.stats_by_vtable.clear();
            st.bail_by_pair.clear();
            st.miss_reasons = [0; 6];
            Some((st.frame_count, st.cache.len(), rows, pairs, miss))
        } else {
            None
        };
        (items, report)
    });
    native_renderer::record_native(frame_items);
    if let Some((frames, cached, rows, pairs, miss)) = report {
        eprintln!(
            "NV_NATIVE_RENDERER stats (frame {frames}, cached templates {cached}, miss[first={} gen={} hdr={} light={} prop={} buf={}]):",
            miss[0], miss[1], miss[2], miss[3], miss[4], miss[5]
        );
        for (vt, draws, hits, misses, bailouts, ns) in rows {
            let ms_per_300 = ns / 1_000_000;
            let us_per_frame = ns / 300_000;
            eprintln!(
                "  vt={vt:08x} draws={draws:7} hits={hits:7} miss={misses:5} bail={bailouts:7} total={ms_per_300:4}ms ({us_per_frame:4} us/fr)"
            );
        }
        for ((vt, pt), cnt) in pairs {
            eprintln!("  bail vt={vt:08x} pass={pt:#05x} count={cnt}");
        }
    }
}

/// Updates the tracked clip-plane flag and flushes any pending batch ahead of a clip-state change.
pub fn note_clip_planes(e: &mut Engine, on: u8) {
    if !is_active() {
        return;
    }
    flush(e);
    STATE.with(|s| s.borrow_mut().clip_state = on);
}

/// Updates the tracked decal-pass flag and flushes any pending batch ahead of decal state changes.
pub fn note_decal_state(e: &mut Engine, on: u8) {
    if !is_active() {
        return;
    }
    flush(e);
    STATE.with(|s| s.borrow_mut().decal_state = on);
}

/// Refreshes frame constants after a mid-pass camera hand-off (e.g., water reflection copy).
pub fn refresh_frame(e: &mut Engine) {
    if !is_active() {
        return;
    }
    flush(e);
    let frame = snapshot_frame(e);
    let globals = snapshot_globals(e);
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.batch.frame = frame;
        st.globals = globals;
        st.cached_sun = None;
    });
}

/// Suspends native extraction across a secondary scene (`scene_draw`: water reflections,
/// first person, 3D menus, extra cameras) so another camera's draws never mix into the world batch.
pub fn suspended<R>(e: &mut Engine, f: impl FnOnce(&mut Engine) -> R) -> R {
    if !is_active() {
        return f(e);
    }
    flush(e);
    set_active(false);
    let out = f(e);
    let frame = snapshot_frame(e);
    let globals = snapshot_globals(e);
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.active = true;
        st.batch.frame = frame;
        st.globals = globals;
        st.cached_sun = None;
    });
    out
}

/// Flushes any accumulated SoA draws into `d3d9-stream` as one `Cmd::NativeScene`.
pub fn flush(e: &mut Engine) {
    if !native_renderer::wanted() {
        return;
    }
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        if st.batch.is_empty() {
            return;
        }
        let n = st.batch.len() as u64;
        let ExtractState {
            batch,
            encode_buf,
            frame_items,
            ..
        } = &mut *st;
        SceneOp::encode_batch_into(batch, encode_buf);
        let ok = native_renderer::submit_scene(e, encode_buf);
        if ok {
            *frame_items += n;
        }
        batch.clear();
    });
}

fn set_active(on: bool) {
    STATE.with(|s| s.borrow_mut().active = on);
}

/// Attempts to handle one plain geometry pass draw via the native 64-bit SoA pipeline.
///
/// Returns `true` when the draw was extracted (warm hit) or captured and drawn (cold miss).
/// Returns `false` when the draw must run through the untouched reference path (after flushing
/// any preceding extracted batch to preserve strict stream order).
#[allow(clippy::too_many_arguments)]
pub fn try_extract_or_capture<F>(
    e: &mut Engine,
    pass: Ptr<RenderPass>,
    pass_type: u32,
    geometry: Ptr<NiGeometry>,
    shader: u32,
    (first, second, third): (bool, bool, bool),
    run_reference: F,
) -> bool
where
    F: FnOnce(&mut Engine),
{
    if !native_renderer::wanted() {
        return false;
    }
    let t0 = stats_on().then(Instant::now);
    let geom_addr = geometry.addr();
    let vtable = e.global::<u32>(shader);

    enum Probe {
        Inactive,
        Ineligible,
        Unpacked,
        Pushed,
        NeedEndPass {
            template_id: u32,
            sort_bucket_key: u64,
            draw_flags: u8,
            rot: [f32; 9],
            pos_scale: [f32; 4],
            bound: [f32; 4],
        },
        Cold {
            key: DrawKey,
            data_addr: u32,
            buffer: u32,
            shader_prop: u32,
            prop_flags: u32,
            prop_flags2: u32,
            alpha_bits: u32,
            fade_bits: u32,
            prop_word_30: u32,
            prop_dist_34: u32,
            tex_sig: u64,
            extra_sig: u64,
            alpha_prop_flags: u16,
            alpha_test_ref: u8,
            light_sig: u64,
            hdr_bits: u32,
            cur_sun_diff: [f32; 3],
            cur_sun_amb: [f32; 3],
            has_dir_sun: bool,
            is_fc_fd: bool,
            sort_flag: u32,
            decal_state: u8,
        },
    }

    let probe = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if !st.active {
            return Probe::Inactive;
        }
        if matches!(
            pass_type,
            0x102 | 0xca | 0xd1 | 4 | 5 | 0x250 | 0x251 | 0x2f6
        ) {
            return Probe::Ineligible;
        }
        if pass_type == 0x230 && !st.globals.pass_230_steady {
            return Probe::Ineligible;
        }

        // Single page-table lookup for the whole NiGeometry object (vtable, controllers, bound,
        // world transform, property state, model data, skin instance).
        let geom_span = e.mem.span(geom_addr);
        let (geom_vtable, controllers, skin, bound_ptr, alpha_prop, shader_prop, data_addr) =
            if let Some(gsp) = geom_span {
                (
                    gsp.u32(0),
                    gsp.u32(OFFSET_CONTROLLERS),
                    gsp.u32(OFFSET_SKIN_INSTANCE),
                    gsp.u32(0x20),
                    gsp.u32(NiGeometry::m_PropertyState.off),
                    gsp.u32(NiGeometry::m_PropertyState.off + 0xc),
                    gsp.u32(NiGeometry::m_spModelData.off),
                )
            } else {
                let prop_base = geom_addr.wrapping_add(NiGeometry::m_PropertyState.off);
                (
                    e.global::<u32>(geom_addr),
                    e.mem.u32(geom_addr.wrapping_add(OFFSET_CONTROLLERS)),
                    e.mem.u32(geom_addr.wrapping_add(OFFSET_SKIN_INSTANCE)),
                    e.global::<u32>(geom_addr.wrapping_add(0x20)),
                    e.global::<u32>(prop_base),
                    e.global::<u32>(prop_base.wrapping_add(0xc)),
                    e.get(geometry, NiGeometry::m_spModelData).addr(),
                )
            };
        if skin != 0 || controllers != 0 {
            return Probe::Ineligible;
        }
        let vt_ok = match st.eligible_vtables.get(&(vtable, geom_vtable)).copied() {
            Some(ok) => ok,
            None => {
                let ok = check_vtable_pair(e, geometry, shader);
                st.eligible_vtables.insert((vtable, geom_vtable), ok);
                ok
            }
        };
        if !vt_ok {
            return Probe::Ineligible;
        }
        if data_addr == 0 {
            return Probe::Unpacked;
        }
        // Top 4 bits of m_usDirtyFlags hold NiGeometryData consistency flags (e.g. STATIC 0x4000);
        // only the low 12 bits indicate dirty vertex/index streams needing re-pack (`stream.rs:300`).
        let (dirty_flags, buffer) = if let Some(dsp) = e.mem.span(data_addr) {
            let b = dsp.u32(0x0c).to_le_bytes();
            let raw_dirty = u16::from_le_bytes([b[2], b[3]]) & 0x0fff;
            (raw_dirty, dsp.u32(NiGeometryData::m_pkBuffData.off))
        } else {
            let data = Ptr::<NiGeometryData>::new(data_addr);
            (
                e.get(data, NiGeometryData::m_usDirtyFlags) & 0x0fff,
                e.get(data, NiGeometryData::m_pkBuffData),
            )
        };
        let strip_count = if buffer != 0 {
            if let Some(bsp) = e.mem.span(buffer) {
                if bsp.u32(0x34) != 0 {
                    bsp.u32(0x48)
                } else {
                    1
                }
            } else if e.mem.u32(buffer.wrapping_add(0x34)) != 0 {
                e.mem.u32(buffer.wrapping_add(0x48))
            } else {
                1
            }
        } else {
            1
        };
        if dirty_flags != 0 || buffer == 0 || strip_count != 1 {
            return Probe::Unpacked;
        }

        let (sort_flag, light_count, light_list) = if let Some(psp) = e.mem.span(pass.addr()) {
            let w4 = psp.u32(4).to_le_bytes();
            let w8 = psp.u32(8).to_le_bytes();
            (u32::from(w4[3]), u32::from(w8[1]), psp.u32(0x0c))
        } else {
            (
                u32::from(e.get(pass, RenderPass::ucSortFlag)),
                u32::from(e.mem.u8(pass.addr().wrapping_add(9))),
                e.mem.u32(pass.addr().wrapping_add(0x0c)),
            )
        };
        let decal_state = st.decal_state;
        let order_flags = u32::from(first)
            | (u32::from(second) << 1)
            | (u32::from(third) << 2)
            | (sort_flag << 3)
            | (u32::from(st.clip_state) << 11)
            | (u32::from(decal_state) << 12);
        let key = DrawKey {
            geometry: geom_addr,
            pass_type,
            shader,
            order_flags,
        };

        let (alpha_prop_flags, alpha_test_ref) = if alpha_prop != 0 {
            if let Some(asp) = e.mem.span(alpha_prop) {
                let b = asp.u32(NiProperty::m_usFlags.off).to_le_bytes();
                (u16::from_le_bytes([b[0], b[1]]), b[2])
            } else {
                (
                    e.get(Ptr::<NiProperty>::new(alpha_prop), NiProperty::m_usFlags),
                    e.mem.u8(alpha_prop.wrapping_add(0x1a)),
                )
            }
        } else {
            (0, 0)
        };

        let (prop_flags, prop_flags2, alpha_bits, fade_bits, prop_word_30, prop_dist_34, tex_sig) =
            if shader_prop != 0 {
                let need_dist = (0x244..=0x24b).contains(&pass_type);
                if let Some(sp) = e.mem.span(shader_prop) {
                    (
                        sp.u32(0x20),
                        sp.u32(0x24),
                        sp.u32(0x28),
                        sp.u32(0x2c),
                        sp.u32(0x30),
                        if need_dist { sp.u32(0x34) } else { 0 },
                        hash_property_textures_span(e, sp),
                    )
                } else {
                    (
                        e.global::<u32>(shader_prop.wrapping_add(0x20)),
                        e.global::<u32>(shader_prop.wrapping_add(0x24)),
                        e.global::<u32>(shader_prop.wrapping_add(0x28)),
                        e.global::<u32>(shader_prop.wrapping_add(0x2c)),
                        e.global::<u32>(shader_prop.wrapping_add(0x30)),
                        if need_dist {
                            e.global::<u32>(shader_prop.wrapping_add(0x34))
                        } else {
                            0
                        },
                        hash_property_textures_slow(e, shader_prop),
                    )
                }
            } else {
                (0, 0, 0, 0, 0, 0, 0)
            };

        let extra_sig = if pass_type == 0x230 {
            let mut h = 0xcbf2_9ce4_8422_2325u64;
            h = mix(h, e.global::<u32>(PASS_230_TO_X));
            h = mix(h, e.global::<u32>(PASS_230_TO_Y));
            if let Some(gsp) = geom_span {
                h = mix(h, gsp.u32(0x8c));
                h = mix(h, gsp.u32(0x90));
            } else {
                h = mix(h, e.global::<u32>(geom_addr.wrapping_add(0x8c)));
                h = mix(h, e.global::<u32>(geom_addr.wrapping_add(0x90)));
            }
            h
        } else {
            0
        };

        let is_fc_fd = pass_type == 0x0fc || pass_type == 0x0fd;
        let globals = st.globals;
        let (light_sig, sun_info) = hash_pass_lights(
            e,
            light_count,
            light_list,
            is_fc_fd,
            globals.hdr_on,
            globals.no_extra,
            globals.extra_light_scale,
            st.sun_light_ptr,
            st.cached_sun,
        );
        let has_dir_sun = sun_info.is_some();
        let uses_hdr_light_scale = !is_fc_fd && (prop_flags & 0x400 != 0) && globals.hdr_on;
        let hdr_bits = if uses_hdr_light_scale {
            globals.hdr_light_scale_bits
        } else if is_fc_fd || has_dir_sun {
            0
        } else {
            globals.hdr_extra_mix_bits
        };
        let cur_gen = native_renderer::destroy_gen();
        let (cur_sun_diff, cur_sun_amb) = if let Some(sun) = sun_info {
            if st.sun_light_ptr == 0 {
                st.sun_light_ptr = sun.light_ptr;
            }
            if st.cached_sun.is_none() && sun.light_ptr == st.sun_light_ptr {
                st.cached_sun = Some(sun);
            }
            if st.batch.frame.sun_valid & SUN_DIR_VALID == 0 {
                st.batch.frame.sun_dir = sun.dir;
                st.batch.frame.sun_valid |= SUN_DIR_VALID;
            }
            if st.batch.frame.sun_valid & SUN_COLOR_VALID == 0 {
                st.batch.frame.sun_diffuse_factor = sun.diffuse;
                st.batch.frame.sun_ambient_factor = sun.ambient;
                st.batch.frame.sun_valid |= SUN_COLOR_VALID;
            }
            (sun.diffuse, sun.ambient)
        } else {
            ([0.0; 3], [0.0; 3])
        };

        let miss_reason = match st.cache.get(&key) {
            None => Some(0usize),
            Some(c) if c.destroy_gen != cur_gen => Some(1),
            Some(c) if c.hdr_bits != hdr_bits => Some(2),
            Some(c) if c.light_sig != light_sig => Some(3),
            Some(c)
                if has_dir_sun
                    && ((!c.has_dynamic_diffuse
                        && !within_pct(&cur_sun_diff, &c.base_sun_diffuse, 0.001))
                        || (c.has_dynamic_diffuse
                            && !can_scale_rgb(&cur_sun_diff, &c.base_sun_diffuse))
                        || (!c.has_dynamic_ambient
                            && !within_pct(&cur_sun_amb, &c.base_sun_ambient, 0.001))
                        || (c.has_dynamic_ambient
                            && !can_scale_rgb(&cur_sun_amb, &c.base_sun_ambient))) =>
            {
                Some(3)
            }
            Some(c)
                if c.shader_prop != shader_prop
                    || c.prop_flags != prop_flags
                    || c.prop_flags2 != prop_flags2
                    || c.alpha_bits != alpha_bits
                    || c.fade_bits != fade_bits
                    || c.prop_word_30 != prop_word_30
                    || c.prop_dist_34 != prop_dist_34
                    || c.tex_sig != tex_sig
                    || c.extra_sig != extra_sig
                    || c.alpha_prop_flags != alpha_prop_flags
                    || c.alpha_test_ref != alpha_test_ref =>
            {
                Some(4)
            }
            Some(c) if c.model_data != data_addr || c.buffer_data != buffer => Some(5),
            Some(c) => {
                let template_id = c.template_id;
                let sort_bucket_key = c.sort_bucket_key;
                let draw_flags = c.draw_flags;
                let (rot, pos_scale) = read_world_transform(e, geom_addr, geom_span);
                let bound = read_world_bound(e, bound_ptr);
                if e.global::<u32>(CURRENT_SHADER) == 0 {
                    st.batch.push_draw(
                        template_id,
                        sort_bucket_key,
                        u16::try_from(pass_type).unwrap_or(0),
                        draw_flags,
                        rot,
                        pos_scale,
                        bound,
                    );
                    return Probe::Pushed;
                }
                return Probe::NeedEndPass {
                    template_id,
                    sort_bucket_key,
                    draw_flags,
                    rot,
                    pos_scale,
                    bound,
                };
            }
        };

        if let Some(reason) = miss_reason {
            if stats_on() {
                st.miss_reasons[reason] += 1;
            }
        }
        Probe::Cold {
            key,
            data_addr,
            buffer,
            shader_prop,
            prop_flags,
            prop_flags2,
            alpha_bits,
            fade_bits,
            prop_word_30,
            prop_dist_34,
            tex_sig,
            extra_sig,
            alpha_prop_flags,
            alpha_test_ref,
            light_sig,
            hdr_bits,
            cur_sun_diff,
            cur_sun_amb,
            has_dir_sun,
            is_fc_fd,
            sort_flag,
            decal_state,
        }
    });

    match probe {
        Probe::Inactive => false,
        Probe::Ineligible => {
            flush(e);
            if let Some(start) = t0 {
                run_reference(e);
                STATE.with(|s| {
                    *s.borrow_mut()
                        .bail_by_pair
                        .entry((vtable, pass_type))
                        .or_insert(0) += 1;
                });
                record_stat(
                    vtable,
                    false,
                    false,
                    true,
                    u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX),
                );
                return true;
            }
            false
        }
        Probe::Unpacked => {
            native_renderer::record_bailout(BailoutReason::UnpackedGeometry);
            flush(e);
            if let Some(start) = t0 {
                run_reference(e);
                STATE.with(|s| {
                    *s.borrow_mut()
                        .bail_by_pair
                        .entry((vtable, 0xffff_0000 | pass_type))
                        .or_insert(0) += 1;
                });
                record_stat(
                    vtable,
                    false,
                    false,
                    true,
                    u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX),
                );
                return true;
            }
            false
        }
        Probe::Pushed => {
            if let Some(start) = t0 {
                record_stat(
                    vtable,
                    true,
                    false,
                    false,
                    u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX),
                );
            }
            true
        }
        Probe::NeedEndPass {
            template_id,
            sort_bucket_key,
            draw_flags,
            rot,
            pos_scale,
            bound,
        } => {
            // Ensure any open reference shader pass ends cleanly before queuing a native SoA span.
            typed_call!(
                crate::shader::FAMILY,
                0x00b9_88e0,
                crate::shader::batch::end_pass(e)
            );
            STATE.with(|s| {
                s.borrow_mut().batch.push_draw(
                    template_id,
                    sort_bucket_key,
                    u16::try_from(pass_type).unwrap_or(0),
                    draw_flags,
                    rot,
                    pos_scale,
                    bound,
                );
            });
            if let Some(start) = t0 {
                record_stat(
                    vtable,
                    true,
                    false,
                    false,
                    u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX),
                );
            }
            true
        }
        Probe::Cold {
            key,
            data_addr,
            buffer,
            shader_prop,
            prop_flags,
            prop_flags2,
            alpha_bits,
            fade_bits,
            prop_word_30,
            prop_dist_34,
            tex_sig,
            extra_sig,
            alpha_prop_flags,
            alpha_test_ref,
            light_sig,
            hdr_bits,
            cur_sun_diff,
            cur_sun_amb,
            has_dir_sun,
            is_fc_fd,
            sort_flag,
            decal_state,
        } => {
            // Cold draw: flush pending SoA batch to keep strict draw order, arm CaptureNext,
            // run reference path once, then attach discovered DynamicBindings.
            flush(e);
            let template_id = STATE.with(|s| {
                let mut st = s.borrow_mut();
                let id = st.next_template_id;
                st.next_template_id = st.next_template_id.wrapping_add(1).max(1);
                id
            });
            let mut initial_dyn = DynamicBindings {
                wvp_vs_reg: 0,
                ..Default::default()
            };
            if (0x244..=0x24b).contains(&pass_type) {
                initial_dyn.flags |= 1;
            }
            if is_fc_fd {
                initial_dyn.light0_dir_vs_reg = 0x19;
                initial_dyn.fog_vs_reg = 0xe;
                initial_dyn.fog_col_vs_reg = 0xf;
                initial_dyn.light0_col_ps_reg = 0x3;
            }
            STATE.with(|s| {
                s.borrow_mut().captured_dyn = initial_dyn;
            });
            submit_op(
                e,
                &SceneOp::CaptureNext {
                    template_id,
                    dynamic: initial_dyn,
                    base_sun_diffuse: cur_sun_diff,
                    base_sun_ambient: cur_sun_amb,
                },
            );

            struct CaptureGuard;
            impl Drop for CaptureGuard {
                fn drop(&mut self) {
                    CAPTURING.store(false, Ordering::Relaxed);
                }
            }
            native_renderer::reset_captured_draws();
            CAPTURING.store(true, Ordering::Relaxed);
            let _capture_guard = CaptureGuard;
            run_reference(e);
            drop(_capture_guard);
            let emitted_draws = native_renderer::captured_draws();

            let discovered = STATE.with(|s| {
                let mut d = s.borrow().captured_dyn;
                if d.wvp_vs_reg == NONE_REG {
                    d.wvp_vs_reg = 0;
                }
                d
            });
            submit_op(
                e,
                &SceneOp::UpdateDynamic {
                    template_id,
                    dynamic: discovered,
                },
            );
            if emitted_draws != 1 {
                submit_op(e, &SceneOp::RetireTemplates(vec![template_id]));
                if let Some(start) = t0 {
                    record_stat(
                        vtable,
                        false,
                        false,
                        true,
                        u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX),
                    );
                }
                return true;
            }

            let is_alpha = second || sort_flag != 0 || decal_state != 0;
            let mut draw_flags = DRAW_HAS_TRANSFORM;
            if is_alpha {
                draw_flags |= DRAW_ALPHA;
            } else {
                draw_flags |= DRAW_STATIC_OPAQUE;
            }
            if (0x244..=0x24b).contains(&pass_type) {
                draw_flags |= DRAW_PASS_244;
            }
            if is_fc_fd {
                draw_flags |= DRAW_PASS_FC;
            }
            if has_dir_sun {
                draw_flags |= DRAW_DIR_LIGHT0;
            }
            let sort_bucket_key = build_sort_key(is_alpha, pass_type, shader, buffer);
            let entry = CachedDraw {
                template_id,
                destroy_gen: native_renderer::destroy_gen(),
                model_data: data_addr,
                buffer_data: buffer,
                shader_prop,
                prop_flags,
                prop_flags2,
                alpha_bits,
                fade_bits,
                prop_word_30,
                prop_dist_34,
                tex_sig,
                extra_sig,
                alpha_prop_flags,
                alpha_test_ref,
                hdr_bits,
                light_sig,
                base_sun_diffuse: cur_sun_diff,
                base_sun_ambient: cur_sun_amb,
                has_dynamic_ambient: discovered.ambient_ps_reg != NONE_REG,
                has_dynamic_diffuse: discovered.light0_col_ps_reg != NONE_REG,
                sort_bucket_key,
                draw_flags,
            };
            let superseded = STATE.with(|s| s.borrow_mut().cache.insert(key, entry));
            if let Some(old) = superseded {
                submit_op(e, &SceneOp::RetireTemplates(vec![old.template_id]));
            }
            if let Some(start) = t0 {
                record_stat(
                    vtable,
                    false,
                    true,
                    false,
                    u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX),
                );
            }
            true
        }
    }
}

fn submit_op(e: &mut Engine, op: &SceneOp) {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        op.encode_into(&mut st.encode_buf);
        let _ = native_renderer::submit_scene(e, &st.encode_buf);
    });
}

fn record_stat(vtable: u32, hit: bool, miss: bool, bailout: bool, ns: u64) {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        let e = st.stats_by_vtable.entry(vtable).or_default();
        e.draws += 1;
        if hit {
            e.hits += 1;
        }
        if miss {
            e.misses += 1;
        }
        if bailout {
            e.bailouts += 1;
        }
        e.ns += ns;
    });
}

/// `NiObjectNET::m_spControllers` (+0x0c, Xbox PDB) and `NiGeometry::m_spSkinInstance` (+0xbc).
const OFFSET_CONTROLLERS: u32 = 0x0c;
const OFFSET_SKIN_INSTANCE: u32 = 0xbc;
/// `BSShaderTextureSet`-backed property texture array count (+0xa8), six array pointers (+0xac..+0xc4),
/// and effect texture block (+0xdc -> +0x6c), capped as in `keep.rs`.
const PROP_TEX_COUNT_OFF: u32 = 0xa8;
const PROP_TEX_ARRAYS_OFF: u32 = 0xac;
const PROP_TEX_ARRAY_SLOTS: u32 = 6;
const PROP_TEX_EFFECT_OFF: u32 = 0xdc;
const PROP_TEX_EFFECT_SRC_OFF: u32 = 0x6c;
const MAX_HASHED_TEXTURES: u32 = 16;

/// Checks whether `(geometry, shader)` vtables use the verified `ShadowLightShader` standard
/// setup with no wrapped `BeginPass` hook.
#[inline]
fn check_vtable_pair(e: &Engine, geometry: Ptr<NiGeometry>, shader: u32) -> bool {
    if !matches!(
        crate::slot_target(e, geometry.addr(), SLOT_RENDER_IMMEDIATE),
        TRI_SHAPE_RENDER_IMMEDIATE | TRI_STRIPS_RENDER_IMMEDIATE
    ) {
        return false;
    }
    crate::slot_target(e, shader, SLOT_BEGIN_PASS) == SHADOW_LIGHT_BEGIN_PASS
        && e.wraps_at(SHADOW_LIGHT_BEGIN_PASS).is_empty()
        && crate::slot_target(e, shader, SLOT_GEOMETRY_A) == SHADOW_LIGHT_GEOM_A
        && crate::slot_target(e, shader, SLOT_GEOMETRY_B) == SHADOW_LIGHT_GEOM_B
        && crate::slot_target(e, shader, SLOT_GEOMETRY_DONE) == SHADOW_LIGHT_GEOM_DONE
        && crate::slot_target(e, shader, SLOT_DRAW) == STANDARD_PREPARE_STREAMS
}

/// Fast-path texture hash reusing an already-validated `Mem::span(shader_prop)`.
#[inline]
fn hash_property_textures_span(e: &Engine, sp: engine_core::mem::Span<'_>) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    let count = (sp.u32(PROP_TEX_COUNT_OFF) & 0xffff).min(MAX_HASHED_TEXTURES);
    h = mix(h, count);
    for slot in 0..PROP_TEX_ARRAY_SLOTS {
        let arr = sp.u32(PROP_TEX_ARRAYS_OFF + 4 * slot);
        h = mix(h, arr);
        if arr != 0 && count > 0 {
            if let Some(asp) = e.mem.span(arr) {
                for i in 0..count {
                    h = mix(h, asp.u32(4 * i));
                }
            } else {
                let mut word_bytes = [0u8; 4];
                for i in 0..count {
                    if e.mem
                        .try_read(arr.wrapping_add(4 * i), &mut word_bytes)
                        .is_ok()
                    {
                        h = mix(h, u32::from_le_bytes(word_bytes));
                    }
                }
            }
        }
    }
    let effect = sp.u32(PROP_TEX_EFFECT_OFF);
    h = mix(h, effect);
    if effect != 0 {
        if let Some(esp) = e.mem.span(effect) {
            h = mix(h, esp.u32(PROP_TEX_EFFECT_SRC_OFF));
        } else {
            let mut word_bytes = [0u8; 4];
            if e.mem
                .try_read(
                    effect.wrapping_add(PROP_TEX_EFFECT_SRC_OFF),
                    &mut word_bytes,
                )
                .is_ok()
            {
                h = mix(h, u32::from_le_bytes(word_bytes));
            }
        }
    }
    h
}

/// Fallback texture hash when `shader_prop` does not lie in a fast-mapped `Mem::span`.
#[cold]
fn hash_property_textures_slow(e: &Engine, shader_prop: u32) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    let mut count_bytes = [0u8; 2];
    let count = if e
        .mem
        .try_read(
            shader_prop.wrapping_add(PROP_TEX_COUNT_OFF),
            &mut count_bytes,
        )
        .is_ok()
    {
        u32::from(u16::from_le_bytes(count_bytes)).min(MAX_HASHED_TEXTURES)
    } else {
        0
    };
    h = mix(h, count);
    let mut word_bytes = [0u8; 4];
    for slot in 0..PROP_TEX_ARRAY_SLOTS {
        let arr = if e
            .mem
            .try_read(
                shader_prop.wrapping_add(PROP_TEX_ARRAYS_OFF + 4 * slot),
                &mut word_bytes,
            )
            .is_ok()
        {
            u32::from_le_bytes(word_bytes)
        } else {
            0
        };
        h = mix(h, arr);
        if arr != 0 {
            for i in 0..count {
                if e.mem
                    .try_read(arr.wrapping_add(4 * i), &mut word_bytes)
                    .is_ok()
                {
                    h = mix(h, u32::from_le_bytes(word_bytes));
                }
            }
        }
    }
    if e.mem
        .try_read(
            shader_prop.wrapping_add(PROP_TEX_EFFECT_OFF),
            &mut word_bytes,
        )
        .is_ok()
    {
        let effect = u32::from_le_bytes(word_bytes);
        h = mix(h, effect);
        if effect != 0
            && e.mem
                .try_read(
                    effect.wrapping_add(PROP_TEX_EFFECT_SRC_OFF),
                    &mut word_bytes,
                )
                .is_ok()
        {
            h = mix(h, u32::from_le_bytes(word_bytes));
        }
    }
    h
}

fn snapshot_frame(e: &mut Engine) -> FrameSceneData {
    let mut frame = FrameSceneData::default();
    let renderer = e.global::<u32>(RENDERER_SINGLETON);
    if renderer != 0 {
        let view_base = renderer.wrapping_add(NiDX9Renderer::m_kView.off);
        for (i, dst) in (0u32..).zip(frame.view_proj.iter_mut()) {
            *dst = e.global::<f32>(view_base.wrapping_add(i * 4));
        }
    }
    for (i, dst) in (0u32..).zip(frame.camera_origin.iter_mut()) {
        *dst = e.global::<f32>(CAMERA_ORIGIN.wrapping_add(i * 4));
    }
    for (i, dst) in (0u32..).zip(frame.camera_eye.iter_mut()) {
        *dst = e.global::<f32>(EYE_POSITION.wrapping_add(i * 4));
    }
    let fog_index = u32::from(super::packet::fog_index(e));
    let fog: u32 = typed_call!(
        super::FAMILY,
        0x00b5_5520,
        super::passes::fog_property(e, fog_index)
    );
    if fog != 0 {
        let near = f32::from_bits(super::packet::fog_field(e, fog, 0x2c));
        let far = f32::from_bits(super::packet::fog_field(e, fog, 0x30));
        let power = f32::from_bits(super::packet::fog_field(e, fog, 0x60));
        if far == 0.0 && near == 0.0 {
            frame.fog_params = [e.global::<f32>(FOG_FAR_DEFAULT), 0.0, 0.0, 0.0];
            for (i, dst) in (0u32..).zip(frame.fog_color.iter_mut()) {
                *dst = f32::from_bits(super::packet::fog_colour_word(e, i));
            }
        } else {
            frame.fog_params = [far, far - near, power, 0.0];
            frame.fog_color = [
                f32::from_bits(super::packet::fog_field(e, fog, 0x20)),
                f32::from_bits(super::packet::fog_field(e, fog, 0x24)),
                f32::from_bits(super::packet::fog_field(e, fog, 0x28)),
                0.0,
            ];
        }
    } else {
        for (i, dst) in (0u32..).zip(frame.fog_params.iter_mut()) {
            *dst = e.global::<f32>(FOG_PARAMETERS.wrapping_add(i * 4));
        }
        for (i, dst) in (0u32..).zip(frame.fog_color.iter_mut()) {
            *dst = e.global::<f32>(FOG_COLOUR.wrapping_add(i * 4));
        }
    }
    for (i, dst) in (0u32..).zip(frame.game_times.iter_mut()) {
        *dst = e.global::<f32>(GAME_TIMES.wrapping_add(i * 4));
    }
    frame.hdr_scale = e.global::<f32>(HDR_LIGHT_SCALE);
    frame.sun_valid = 0;
    frame.frustum_valid = 0;
    frame
}

#[inline]
fn read_world_transform(
    e: &Engine,
    geometry: u32,
    geom_span: Option<engine_core::mem::Span<'_>>,
) -> ([f32; 9], [f32; 4]) {
    if let Some(sp) = geom_span {
        let rot = [
            f32::from_bits(sp.u32(0x68)),
            f32::from_bits(sp.u32(0x6c)),
            f32::from_bits(sp.u32(0x70)),
            f32::from_bits(sp.u32(0x74)),
            f32::from_bits(sp.u32(0x78)),
            f32::from_bits(sp.u32(0x7c)),
            f32::from_bits(sp.u32(0x80)),
            f32::from_bits(sp.u32(0x84)),
            f32::from_bits(sp.u32(0x88)),
        ];
        let pos_scale = [
            f32::from_bits(sp.u32(0x8c)),
            f32::from_bits(sp.u32(0x90)),
            f32::from_bits(sp.u32(0x94)),
            f32::from_bits(sp.u32(0x98)),
        ];
        return (rot, pos_scale);
    }
    let base = geometry.wrapping_add(0x68);
    let mut rot = [0.0f32; 9];
    for (i, dst) in (0u32..).zip(rot.iter_mut()) {
        *dst = e.global::<f32>(base.wrapping_add(i * 4));
    }
    let mut pos_scale = [0.0f32; 4];
    for (i, dst) in (0u32..).zip(pos_scale.iter_mut()) {
        *dst = e.global::<f32>(base.wrapping_add(0x24 + i * 4));
    }
    (rot, pos_scale)
}

#[inline]
fn read_world_bound(e: &Engine, bound_ptr: u32) -> [f32; 4] {
    let ptr = if bound_ptr == 0 {
        NULL_BOUND
    } else {
        bound_ptr
    };
    if let Some(sp) = e.mem.span(ptr) {
        return [
            f32::from_bits(sp.u32(0)),
            f32::from_bits(sp.u32(4)),
            f32::from_bits(sp.u32(8)),
            f32::from_bits(sp.u32(12)),
        ];
    }
    let mut out = [0.0f32; 4];
    for (i, dst) in (0u32..).zip(out.iter_mut()) {
        *dst = e.global::<f32>(ptr.wrapping_add(i * 4));
    }
    out
}

/// Returns true when every channel of `cur` stays within `tol` relative error of `base`.
#[inline]
fn within_pct(cur: &[f32; 3], base: &[f32; 3], tol: f32) -> bool {
    for k in 0..3 {
        let c = cur[k];
        let b = base[k];
        if b <= 1e-6 {
            if c > 1e-6 {
                return false;
            }
        } else if (c - b).abs() > b * tol {
            return false;
        }
    }
    true
}

/// Returns true when `scale_reg_rgb` can rescale `base` to `cur` accurately (non-zero base
/// channels within `[0.5x, 2.0x]` of captured value, avoiding division by near-zero).
#[inline]
fn can_scale_rgb(cur: &[f32; 3], base: &[f32; 3]) -> bool {
    for k in 0..3 {
        let c = cur[k];
        let b = base[k];
        if b <= 1e-6 {
            if c > 1e-6 {
                return false;
            }
        } else if c < b * 0.5 || c > b * 2.0 {
            return false;
        }
    }
    true
}

/// `NiLight` / `NiDirectionalLight` / `NiPointLight` field offsets read for light hashing and sun extraction.
const LIGHT_POS_X_OFF: u32 = 0x8c;
const LIGHT_POS_Y_OFF: u32 = 0x90;
const LIGHT_POS_Z_OFF: u32 = 0x94;
const LIGHT_DIMMER_OFF: u32 = 0xc4;
const LIGHT_AMBIENT_R_OFF: u32 = 0xc8;
const LIGHT_AMBIENT_G_OFF: u32 = 0xcc;
const LIGHT_AMBIENT_B_OFF: u32 = 0xd0;
const LIGHT_DIFFUSE_R_OFF: u32 = 0xd4;
const LIGHT_DIFFUSE_G_OFF: u32 = 0xd8;
const LIGHT_DIFFUSE_B_OFF: u32 = 0xdc;
const LIGHT_RADIUS_OFF: u32 = 0xe0;
const LIGHT_DIR_X_OFF: u32 = 0xf0;
const LIGHT_DIR_Y_OFF: u32 = 0xf4;
const LIGHT_DIR_Z_OFF: u32 = 0xf8;

/// Reads directional sun light `(dir, diffuse_factor, ambient_factor)` scaled by `strength`
/// (capped to 1.0 without HDR) and `EXTRA_LIGHT_SCALE` on diffuse in `(base * strength) * extra`
/// order, matching `shader::lighting::light_setup`.
#[inline]
fn read_sun_info(
    e: &Engine,
    light: u32,
    hdr_on: bool,
    no_extra: bool,
    extra_light_scale: f32,
) -> SunInfo {
    let mut strength = e.global::<f32>(light.wrapping_add(LIGHT_DIMMER_OFF));
    if !hdr_on && strength > 1.0 {
        strength = 1.0;
    }
    let amb = [
        e.global::<f32>(light.wrapping_add(LIGHT_AMBIENT_R_OFF)) * strength,
        e.global::<f32>(light.wrapping_add(LIGHT_AMBIENT_G_OFF)) * strength,
        strength * e.global::<f32>(light.wrapping_add(LIGHT_AMBIENT_B_OFF)),
    ];
    let mut diff = [
        e.global::<f32>(light.wrapping_add(LIGHT_DIFFUSE_R_OFF)) * strength,
        e.global::<f32>(light.wrapping_add(LIGHT_DIFFUSE_G_OFF)) * strength,
        strength * e.global::<f32>(light.wrapping_add(LIGHT_DIFFUSE_B_OFF)),
    ];
    if hdr_on && !no_extra {
        for c in &mut diff {
            *c *= extra_light_scale;
        }
    }
    let dir = [
        e.global::<f32>(light.wrapping_add(LIGHT_DIR_X_OFF)),
        e.global::<f32>(light.wrapping_add(LIGHT_DIR_Y_OFF)),
        e.global::<f32>(light.wrapping_add(LIGHT_DIR_Z_OFF)),
    ];
    SunInfo {
        light_ptr: light,
        dir,
        diffuse: diff,
        ambient: amb,
    }
}

const DIR_LIGHT_HASH_OFFS: [u32; 10] = [
    LIGHT_DIMMER_OFF,
    LIGHT_AMBIENT_R_OFF,
    LIGHT_AMBIENT_G_OFF,
    LIGHT_AMBIENT_B_OFF,
    LIGHT_DIFFUSE_R_OFF,
    LIGHT_DIFFUSE_G_OFF,
    LIGHT_DIFFUSE_B_OFF,
    LIGHT_DIR_X_OFF,
    LIGHT_DIR_Y_OFF,
    LIGHT_DIR_Z_OFF,
];

const POINT_LIGHT_HASH_OFFS: [u32; 11] = [
    LIGHT_POS_X_OFF,
    LIGHT_POS_Y_OFF,
    LIGHT_POS_Z_OFF,
    LIGHT_DIMMER_OFF,
    LIGHT_AMBIENT_R_OFF,
    LIGHT_AMBIENT_G_OFF,
    LIGHT_AMBIENT_B_OFF,
    LIGHT_DIFFUSE_R_OFF,
    LIGHT_DIFFUSE_G_OFF,
    LIGHT_DIFFUSE_B_OFF,
    LIGHT_RADIUS_OFF,
];

#[inline]
fn hash_dir_light(e: &Engine, mut h: u64, light: u32) -> u64 {
    if let Some(lsp) = e.mem.span(light) {
        for off in DIR_LIGHT_HASH_OFFS {
            h = mix(h, lsp.u32(off));
        }
    } else {
        for off in DIR_LIGHT_HASH_OFFS {
            h = mix(h, e.mem.u32(light.wrapping_add(off)));
        }
    }
    h
}

#[inline]
fn hash_point_light(e: &Engine, mut h: u64, light: u32) -> u64 {
    if let Some(lsp) = e.mem.span(light) {
        for off in POINT_LIGHT_HASH_OFFS {
            h = mix(h, lsp.u32(off));
        }
    } else {
        for off in POINT_LIGHT_HASH_OFFS {
            h = mix(h, e.mem.u32(light.wrapping_add(off)));
        }
    }
    h
}

/// Hashes the pass's active lights so light additions, point-light movement, or secondary light
/// changes invalidate the template, while directional light 0's world direction and smoothly
/// drifting time-of-day diffuse/ambient colors are extracted into `FrameSceneData` for `Prepare`.
#[allow(clippy::too_many_arguments)]
fn hash_pass_lights(
    e: &Engine,
    count: u32,
    list: u32,
    is_fc_fd: bool,
    hdr_on: bool,
    no_extra: bool,
    extra_light_scale: f32,
    active_sun_ptr: u32,
    cached_sun: Option<SunInfo>,
) -> (u64, Option<SunInfo>) {
    let mut h = 0xcbf2_9ce4_8422_2325u64 ^ u64::from(count);
    let mut sun_info = None;
    let sun_or_read = |light: u32| -> SunInfo {
        if let Some(sun) = cached_sun {
            if sun.light_ptr == light {
                return sun;
            }
        }
        read_sun_info(e, light, hdr_on, no_extra, extra_light_scale)
    };
    if is_fc_fd {
        if list != 0 {
            let ssl = e.mem.u32(list);
            h = mix(h, ssl);
            if ssl != 0 {
                let (w_d0, light) = if let Some(ssp) = e.mem.span(ssl) {
                    (ssp.u32(0xd0), ssp.u32(0xf8))
                } else {
                    (
                        e.mem.u32(ssl.wrapping_add(0xd0)),
                        e.mem.u32(ssl.wrapping_add(0xf8)),
                    )
                };
                h = mix(h, w_d0);
                h = mix(h, light);
                if light != 0 && (active_sun_ptr == 0 || light == active_sun_ptr) {
                    sun_info = Some(sun_or_read(light));
                } else if light != 0 {
                    h = hash_dir_light(e, h, light);
                }
            }
        }
        return (h, sun_info);
    }
    if count == 0 || list == 0 {
        return (h, None);
    }
    let n = count.min(16);
    let list_span = e.mem.span(list);
    for i in 0..n {
        let ssl = if let Some(lsp) = list_span {
            lsp.u32(i * 4)
        } else {
            e.mem.u32(list.wrapping_add(i * 4))
        };
        h = mix(h, ssl);
        if ssl == 0 {
            continue;
        }
        let (w_d0, w_f4, light) = if let Some(ssp) = e.mem.span(ssl) {
            (ssp.u32(0xd0), ssp.u32(0xf4), ssp.u32(0xf8))
        } else {
            (
                e.mem.u32(ssl.wrapping_add(0xd0)),
                e.mem.u32(ssl.wrapping_add(0xf4)),
                e.mem.u32(ssl.wrapping_add(0xf8)),
            )
        };
        let is_point = (w_f4 & 0xff) != 0;
        h = mix(h, w_f4);
        h = mix(h, light);
        if light == 0 {
            continue;
        }
        h = mix(h, w_d0);
        if is_point {
            h = hash_point_light(e, h, light);
        } else if i == 0 && (active_sun_ptr == 0 || light == active_sun_ptr) {
            // Directional light 0 matching the frame's primary sun light: hash per-object weight
            // (`ssl+0xd0`) and extract global sun direction + linear color factors.
            sun_info = Some(sun_or_read(light));
        } else {
            h = hash_dir_light(e, h, light);
        }
    }
    (h, sun_info)
}

#[inline(always)]
fn mix(mut h: u64, word: u32) -> u64 {
    h ^= u64::from(word);
    h.wrapping_mul(0x0100_0000_01b3)
}

/// Builds a 64-bit sort key grouping opaque draws by `(pass_type, shader, buffer)`.
#[inline]
fn build_sort_key(is_alpha: bool, pass_type: u32, shader: u32, buffer: u32) -> u64 {
    if is_alpha {
        (4u64 << 60) | u64::from(pass_type & 0xffff)
    } else {
        let bucket = 1u64 << 60;
        let pipe = u64::from(pass_type & 0xffff) << 44;
        let mat = u64::from((shader >> 4) & 0xffff) << 28;
        let mesh = u64::from((buffer >> 4) & 0xfff) << 16;
        bucket | pipe | mat | mesh
    }
}

#[cfg(test)]
mod extract_tests {
    use super::*;

    /// `check_vtable_pair` requires `SHADOW_LIGHT_BEGIN_PASS` (`0x00b7_af80`) in slot `0xf0`
    /// alongside the standard `ShadowLightShader` geometry slots and `NiTriShape`/`NiTriStrips`.
    #[test]
    fn check_vtable_pair_requires_shadow_light_begin_pass() {
        let mut e = Engine::new();
        let g_vt = e.mem.alloc(0x100);
        let s_vt = e.mem.alloc(0x120);
        let geom = e.mem.alloc(0x10);
        let shader = e.mem.alloc(0x10);
        e.mem.set_u32(geom, g_vt);
        e.mem.set_u32(shader, s_vt);
        e.mem
            .set_u32(g_vt + SLOT_RENDER_IMMEDIATE, TRI_SHAPE_RENDER_IMMEDIATE);
        e.mem
            .set_u32(s_vt + SLOT_BEGIN_PASS, SHADOW_LIGHT_BEGIN_PASS);
        e.mem.set_u32(s_vt + SLOT_GEOMETRY_A, SHADOW_LIGHT_GEOM_A);
        e.mem.set_u32(s_vt + SLOT_GEOMETRY_B, SHADOW_LIGHT_GEOM_B);
        e.mem
            .set_u32(s_vt + SLOT_GEOMETRY_DONE, SHADOW_LIGHT_GEOM_DONE);
        e.mem.set_u32(s_vt + SLOT_DRAW, STANDARD_PREPARE_STREAMS);
        assert!(check_vtable_pair(&e, Ptr::new(geom), shader));
        e.mem
            .set_u32(s_vt + SLOT_BEGIN_PASS, SHADOW_LIGHT_BEGIN_PASS + 0x10);
        assert!(!check_vtable_pair(&e, Ptr::new(geom), shader));
    }

    /// `read_sun_info` applies `extra_light_scale` only to diffuse (when HDR is on and
    /// `NO_EXTRA_LIGHT_SCALE` is clear) in `(base * strength) * extra` order, leaving ambient
    /// scaled by `strength` alone, matching `shader::lighting::light_setup`.
    #[test]
    fn read_sun_info_scales_diffuse_only_by_extra_light_scale() {
        let mut e = Engine::new();
        let light = e.mem.alloc(0x100);
        let base_r = 0.7f32;
        let strength = 1.3f32;
        let extra = 1.9f32;
        assert_ne!(
            ((base_r * strength) * extra).to_bits(),
            (base_r * (strength * extra)).to_bits(),
            "test inputs must distinguish multiplication order"
        );
        e.mem.set_f32(light + LIGHT_DIMMER_OFF, strength);
        e.mem.set_f32(light + LIGHT_AMBIENT_R_OFF, 0.25);
        e.mem.set_f32(light + LIGHT_AMBIENT_G_OFF, 0.5);
        e.mem.set_f32(light + LIGHT_AMBIENT_B_OFF, 0.75);
        e.mem.set_f32(light + LIGHT_DIFFUSE_R_OFF, base_r);
        e.mem.set_f32(light + LIGHT_DIFFUSE_G_OFF, 0.25);
        e.mem.set_f32(light + LIGHT_DIFFUSE_B_OFF, 0.125);
        let hdr = read_sun_info(&e, light, true, false, extra);
        assert_eq!(hdr.ambient[0].to_bits(), (0.25 * strength).to_bits());
        assert_eq!(
            hdr.diffuse[0].to_bits(),
            ((base_r * strength) * extra).to_bits()
        );
        let ldr = read_sun_info(&e, light, false, false, extra);
        assert_eq!(ldr.ambient, [0.25, 0.5, 0.75]);
        assert_eq!(ldr.diffuse, [base_r, 0.25, 0.125]);
    }
}
