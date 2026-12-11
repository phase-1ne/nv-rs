//! Opt-in switch and compatibility bailout gate for the native 64-bit rendering pipeline
//! (`NV_NATIVE_RENDERER=1`). Off by default and forced off under `NV_PRESET=vanilla`, recording
//! runs (`NV_D3D9_RECORD`), or when an extender or fix row hooks a draw-path address.

use crate::typed::FamilyId;
use crate::Engine;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering::Relaxed};
use std::sync::OnceLock;

/// Hook registered by `engine-platform` to push a [`d3d9_stream::Cmd::NativeScene`] payload
/// straight into the D3D9 command stream under the device lock.
type SceneSubmitFn = fn(&mut Engine, &[u8]) -> bool;
static SCENE_SUBMITTER: OnceLock<SceneSubmitFn> = OnceLock::new();
/// Monotonically incremented whenever a forwarded D3D9 resource is destroyed or the device resets.
static DESTROY_GEN: AtomicU64 = AtomicU64::new(1);
/// Set true only while the active backend actually handles `Cmd::NativeScene` (`d3d9-wgpu`).
static BACKEND_SUPPORTED: AtomicBool = AtomicBool::new(false);
/// Counts actual D3D9 draw submissions emitted while a cold draw is being captured.
static CAPTURED_DRAWS: AtomicU32 = AtomicU32::new(0);

/// Registers the platform layer's `Cmd::NativeScene` submitter (called once on device creation).
pub fn register_submitter(f: SceneSubmitFn) {
    let _ = SCENE_SUBMITTER.set(f);
}

/// Submits an encoded `d3d9_stream::scene::SceneOp` payload into the backend stream.
#[inline]
pub fn submit_scene(e: &mut Engine, payload: &[u8]) -> bool {
    match SCENE_SUBMITTER.get() {
        Some(f) => f(e, payload),
        None => false,
    }
}

/// Bumps the global D3D9 resource destruction / reset generation counter.
#[inline]
pub fn bump_destroy_gen() {
    DESTROY_GEN.fetch_add(1, Relaxed);
}

/// Current D3D9 resource destruction / reset generation counter.
#[inline(always)]
pub fn destroy_gen() -> u64 {
    DESTROY_GEN.load(Relaxed)
}

/// Marks whether the currently active D3D9 backend handles `Cmd::NativeScene` (wgpu only).
pub fn set_backend_supported(supported: bool) {
    BACKEND_SUPPORTED.store(supported, Relaxed);
}

/// Returns true only when the active backend supports `Cmd::NativeScene`.
#[inline(always)]
pub fn backend_supported() -> bool {
    BACKEND_SUPPORTED.load(Relaxed)
}

/// Resets the cold-draw submission counter before running a cold reference pass.
#[inline(always)]
pub fn reset_captured_draws() {
    CAPTURED_DRAWS.store(0, Relaxed);
}

/// Records one D3D9 draw call submitted on main while `NV_NATIVE_RENDERER` is active.
#[inline(always)]
pub fn note_draw_submitted() {
    CAPTURED_DRAWS.fetch_add(1, Relaxed);
}

/// Returns how many D3D9 draw calls were submitted since [`reset_captured_draws`].
#[inline(always)]
pub fn captured_draws() -> u32 {
    CAPTURED_DRAWS.load(Relaxed)
}

/// `NV_NATIVE_RENDERER` parsed once: 0 uninitialized, 1 off, 2 on.
static SWITCH: AtomicU8 = AtomicU8::new(0);
/// Set by the host when `NV_PRESET=vanilla` is active; overrides `NV_NATIVE_RENDERER=1`.
static VANILLA: AtomicBool = AtomicBool::new(false);
/// Set by the host when `NV_D3D9_RECORD` or another incompatible recording mode is active.
static RECORDING: AtomicBool = AtomicBool::new(false);

/// Why a frame, pass, or draw item bailed out from the native 64-bit pipeline to the reference path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BailoutReason {
    Disabled,
    VanillaPreset,
    RecordingActive,
    DrawThreadActive,
    HookedDrawSet(u32),
    NonDirectFamily(FamilyId),
    OverridableHook(u32),
    UnrecognizedShader(u32),
    NonZeroRenderMode(u32),
    OverlayBetweenHalves,
    UnpackedGeometry,
    ImmediateParticleDraw,
    UnsupportedBackend,
}

impl BailoutReason {
    fn slot(self) -> usize {
        match self {
            Self::Disabled => 0,
            Self::VanillaPreset => 1,
            Self::RecordingActive => 2,
            Self::DrawThreadActive => 3,
            Self::HookedDrawSet(_) => 4,
            Self::NonDirectFamily(_) => 5,
            Self::OverridableHook(_) => 6,
            Self::UnrecognizedShader(_) => 7,
            Self::NonZeroRenderMode(_) => 8,
            Self::OverlayBetweenHalves => 9,
            Self::UnpackedGeometry => 10,
            Self::ImmediateParticleDraw => 11,
            Self::UnsupportedBackend => 12,
        }
    }
}

const BAILOUT_SLOTS: usize = 13;
static BAILOUT_COUNTS: [AtomicU64; BAILOUT_SLOTS] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];
static NATIVE_FRAMES: AtomicU64 = AtomicU64::new(0);
static NATIVE_ITEMS: AtomicU64 = AtomicU64::new(0);

/// Parses `NV_NATIVE_RENDERER` (case-insensitive `1`, `on`, `true`). Off when unset or empty.
pub fn parse(value: Option<&str>) -> bool {
    value.is_some_and(|v| {
        let t = v.trim();
        t == "1" || t.eq_ignore_ascii_case("on") || t.eq_ignore_ascii_case("true")
    })
}

/// Whether the process environment asked for `NV_NATIVE_RENDERER`.
#[inline(always)]
pub fn wanted() -> bool {
    match SWITCH.load(Relaxed) {
        1 => false,
        2 => true,
        _ => {
            let on = parse(std::env::var("NV_NATIVE_RENDERER").ok().as_deref());
            SWITCH.store(if on { 2 } else { 1 }, Relaxed);
            on
        }
    }
}

/// Marks whether `NV_PRESET=vanilla` is active. Vanilla always keeps the native pipeline off.
pub fn set_vanilla(on: bool) {
    VANILLA.store(on, Relaxed);
}

/// Marks whether a stream recording (`NV_D3D9_RECORD`) is active.
pub fn set_recording(on: bool) {
    RECORDING.store(on, Relaxed);
}

/// Checks whether the native 64-bit rendering pipeline may run for `e` given the required direct
/// families and hooked draw-set addresses. Returns `Ok(())` when active or `Err(BailoutReason)`.
pub fn check_frame(
    e: &Engine,
    required_families: &[FamilyId],
    hooked_draw_set: &[u32],
    overlay: bool,
) -> Result<(), BailoutReason> {
    if !wanted() {
        return Err(BailoutReason::Disabled);
    }
    if VANILLA.load(Relaxed) {
        return Err(BailoutReason::VanillaPreset);
    }
    if RECORDING.load(Relaxed) {
        return Err(BailoutReason::RecordingActive);
    }
    if !BACKEND_SUPPORTED.load(Relaxed) {
        return Err(BailoutReason::UnsupportedBackend);
    }
    if crate::draw_thread::is_on(e) {
        return Err(BailoutReason::DrawThreadActive);
    }
    if overlay {
        return Err(BailoutReason::OverlayBetweenHalves);
    }
    for &addr in hooked_draw_set {
        if !e.wraps_at(addr).is_empty() {
            return Err(BailoutReason::HookedDrawSet(addr));
        }
    }
    for &fam in required_families {
        if !e.typed_family_direct(fam) {
            return Err(BailoutReason::NonDirectFamily(fam));
        }
    }
    Ok(())
}

/// Records a bailout reason for telemetry and tests.
#[inline]
pub fn record_bailout(reason: BailoutReason) {
    BAILOUT_COUNTS[reason.slot()].fetch_add(1, Relaxed);
}

/// Records native frames and items emitted through the native pipeline.
#[inline]
pub fn record_native(items: u64) {
    NATIVE_FRAMES.fetch_add(1, Relaxed);
    NATIVE_ITEMS.fetch_add(items, Relaxed);
}

/// Returns total bailouts recorded for `reason`.
pub fn bailout_count(reason: BailoutReason) -> u64 {
    BAILOUT_COUNTS[reason.slot()].load(Relaxed)
}

/// Returns `(native_frames, native_items)` recorded so far.
pub fn native_counts() -> (u64, u64) {
    (NATIVE_FRAMES.load(Relaxed), NATIVE_ITEMS.load(Relaxed))
}

#[doc(hidden)]
pub fn set_wanted_for_test(on: Option<bool>) {
    SWITCH.store(
        match on {
            None => 0,
            Some(false) => 1,
            Some(true) => 2,
        },
        Relaxed,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn parse_switch_values() {
        assert!(!parse(None));
        assert!(!parse(Some("")));
        assert!(!parse(Some("0")));
        assert!(!parse(Some("off")));
        assert!(parse(Some("1")));
        assert!(parse(Some(" on ")));
        assert!(parse(Some("TRUE")));
    }

    #[test]
    fn vanilla_and_recording_override_switch() {
        let _g = TEST_LOCK.lock().unwrap();
        let e = Engine::new_untyped_for_test();
        set_wanted_for_test(Some(false));
        set_vanilla(false);
        set_recording(false);
        set_backend_supported(false);
        assert_eq!(
            check_frame(&e, &[], &[], false),
            Err(BailoutReason::Disabled)
        );

        set_wanted_for_test(Some(true));
        assert_eq!(
            check_frame(&e, &[], &[], false),
            Err(BailoutReason::UnsupportedBackend)
        );
        set_backend_supported(true);
        assert_eq!(check_frame(&e, &[], &[], false), Ok(()));

        set_vanilla(true);
        assert_eq!(
            check_frame(&e, &[], &[], false),
            Err(BailoutReason::VanillaPreset)
        );
        set_vanilla(false);

        set_recording(true);
        assert_eq!(
            check_frame(&e, &[], &[], false),
            Err(BailoutReason::RecordingActive)
        );
        set_recording(false);

        assert_eq!(
            check_frame(&e, &[], &[], true),
            Err(BailoutReason::OverlayBetweenHalves)
        );
        set_wanted_for_test(None);
    }

    #[test]
    fn bailout_on_non_direct_family_and_counters() {
        let _g = TEST_LOCK.lock().unwrap();
        let e = Engine::new_untyped_for_test();
        set_wanted_for_test(Some(true));
        set_vanilla(false);
        set_recording(false);
        set_backend_supported(true);

        let fam = FamilyId::new(10);
        assert_eq!(
            check_frame(&e, &[fam], &[], false),
            Err(BailoutReason::NonDirectFamily(fam))
        );

        let before = bailout_count(BailoutReason::UnrecognizedShader(0));
        record_bailout(BailoutReason::UnrecognizedShader(0x010b_0000));
        assert_eq!(
            bailout_count(BailoutReason::UnrecognizedShader(0)),
            before + 1
        );

        let (f0, i0) = native_counts();
        record_native(42);
        assert_eq!(native_counts(), (f0 + 1, i0 + 42));
        set_wanted_for_test(None);
    }
}
