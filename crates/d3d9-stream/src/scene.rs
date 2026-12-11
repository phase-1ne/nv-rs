//! Frame-boundary 64-bit SoA scene payload (`ExtractedScene`) and template capture tags carried
//! through [`crate::Cmd::NativeScene`] from main-thread `Extract` to render-thread
//! `Prepare -> Queue -> Render`.

use std::fmt;

/// Sentinel register index meaning a dynamic constant slot is unused by this shader pass.
pub const NONE_REG: u16 = u16::MAX;

/// Binary magic header guarding [`SceneOp`] wire payloads.
const SCENE_MAGIC: u32 = 0x4e56_5331; // "NVS1"

/// Per-draw bit flags packed into [`ExtractedScene::flags`].
pub const DRAW_STATIC_OPAQUE: u8 = 1 << 0;
pub const DRAW_ALPHA: u8 = 1 << 1;
pub const DRAW_HAS_TRANSFORM: u8 = 1 << 2;
pub const DRAW_PASS_244: u8 = 1 << 3;
pub const DRAW_DIR_LIGHT0: u8 = 1 << 4;
pub const DRAW_PASS_FC: u8 = 1 << 5;

/// Bit flags packed into [`FrameSceneData::sun_valid`].
pub const SUN_DIR_VALID: u8 = 1 << 0;
pub const SUN_COLOR_VALID: u8 = 1 << 1;

/// Exact shader constant register slots discovered from `NiD3DShaderConstantMap` on cold capture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DynamicBindings {
    /// Vertex float register for `WorldViewProj` (4 rows; `NONE_REG` if unused).
    pub wvp_vs_reg: u16,
    /// Vertex float register for `EyePos` (1 row; `NONE_REG` if unused).
    pub eye_vs_reg: u16,
    /// Pixel float register for `EyePos` (1 row; `NONE_REG` if unused).
    pub eye_ps_reg: u16,
    /// Vertex float register for `EyeDirection` (`0x244..=0x24b`, 1 row; `NONE_REG` if unused).
    pub eye_dir_vs_reg: u16,
    /// Pixel float register for `EyeDirection` (`0x244..=0x24b`, 1 row; `NONE_REG` if unused).
    pub eye_dir_ps_reg: u16,
    /// Vertex float register for `ShadowProjection` (4 rows; `NONE_REG` if unused).
    pub shadow_proj_vs_reg: u16,
    /// Vertex float register for `FogParams` (1 row; `NONE_REG` if unused).
    pub fog_vs_reg: u16,
    /// Pixel float register for `FogParams` (1 row; `NONE_REG` if unused).
    pub fog_ps_reg: u16,
    /// Vertex float register for `FogColor` (1 row; `NONE_REG` if unused).
    pub fog_col_vs_reg: u16,
    /// Pixel float register for `FogColor` (1 row; `NONE_REG` if unused).
    pub fog_col_ps_reg: u16,
    /// Vertex float register for `GameTimes` (1 row; `NONE_REG` if unused).
    pub time_vs_reg: u16,
    /// Pixel float register for `GameTimes` (1 row; `NONE_REG` if unused).
    pub time_ps_reg: u16,
    /// Vertex float register for directional light 0 (`LIGHT_VECTORS[0]` or `0x19` for `0xfc`/`0xfd`).
    pub light0_dir_vs_reg: u16,
    /// Pixel float register for directional light 0 (`LIGHT_VECTORS[0]`, e.g. `c18`).
    pub light0_dir_ps_reg: u16,
    /// Pixel float register for directional light 0 color (`LIGHT_COLOURS[0]`, `0x011fa0d0`).
    pub light0_col_ps_reg: u16,
    /// Pixel float register for ambient/emittance color (`AMBIENT_COLOUR`, `0x011fa0c0`).
    pub ambient_ps_reg: u16,
    /// Non-zero when the pass uses the `0x244..=0x24b` eye-position/direction formula.
    pub flags: u16,
}

impl Default for DynamicBindings {
    fn default() -> Self {
        Self {
            wvp_vs_reg: NONE_REG,
            eye_vs_reg: NONE_REG,
            eye_ps_reg: NONE_REG,
            eye_dir_vs_reg: NONE_REG,
            eye_dir_ps_reg: NONE_REG,
            shadow_proj_vs_reg: NONE_REG,
            fog_vs_reg: NONE_REG,
            fog_ps_reg: NONE_REG,
            fog_col_vs_reg: NONE_REG,
            fog_col_ps_reg: NONE_REG,
            time_vs_reg: NONE_REG,
            time_ps_reg: NONE_REG,
            light0_dir_vs_reg: NONE_REG,
            light0_dir_ps_reg: NONE_REG,
            light0_col_ps_reg: NONE_REG,
            ambient_ps_reg: NONE_REG,
            flags: 0,
        }
    }
}

/// Frame-wide camera, fog, and time constants snapshotted once at frame/pass start.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FrameSceneData {
    /// Row-major `NiDX9Renderer::m_kView` (world-to-clip view-projection relative to `camera_origin`).
    pub view_proj: [f32; 16],
    /// World origin subtracted in `make_matrix` (`011f474c`).
    pub camera_origin: [f32; 3],
    /// Camera eye world position (`011fa2a0`).
    pub camera_eye: [f32; 3],
    /// Six inward-facing world-space frustum planes `(nx, ny, nz, d)` for culling.
    pub frustum_planes: [[f32; 4]; 6],
    /// Fog parameters (`011fa280`).
    pub fog_params: [f32; 4],
    /// Fog color (`011fa290`).
    pub fog_color: [f32; 4],
    /// Shader animation times (`011f940c`).
    pub game_times: [f32; 4],
    /// HDR exposure scale (`011f9184`).
    pub hdr_scale: f32,
    /// Active directional sun world direction (`light + 0xf0..+0xf8`).
    pub sun_dir: [f32; 3],
    /// Linear diffuse color factor of directional light 0 (`diffuse * dimmer * weight * scales`).
    pub sun_diffuse_factor: [f32; 3],
    /// Linear ambient color factor of directional light 0 (`ambient * dimmer`).
    pub sun_ambient_factor: [f32; 3],
    /// Non-zero when `sun_dir` holds a valid directional light direction for this batch.
    pub sun_valid: u8,
    /// Non-zero when `frustum_planes` are valid for culling.
    pub frustum_valid: u8,
}

/// Structure-of-Arrays batch of extracted world draws ready for render-thread `Prepare -> Queue -> Render`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ExtractedScene {
    pub frame: FrameSceneData,
    pub template_ids: Vec<u32>,
    pub sort_keys: Vec<u64>,
    pub pass_types: Vec<u16>,
    pub flags: Vec<u8>,
    /// Row-major `NiMatrix3` rotation per draw (9 floats).
    pub world_rot: Vec<[f32; 9]>,
    /// `[tx, ty, tz, scale]` per draw.
    pub world_pos_scale: Vec<[f32; 4]>,
    /// World bounding sphere `[cx, cy, cz, radius]` per draw.
    pub world_bound: Vec<[f32; 4]>,
}

impl ExtractedScene {
    pub fn with_capacity(cap: usize) -> Self {
        Self {
            frame: FrameSceneData::default(),
            template_ids: Vec::with_capacity(cap),
            sort_keys: Vec::with_capacity(cap),
            pass_types: Vec::with_capacity(cap),
            flags: Vec::with_capacity(cap),
            world_rot: Vec::with_capacity(cap),
            world_pos_scale: Vec::with_capacity(cap),
            world_bound: Vec::with_capacity(cap),
        }
    }

    pub fn clear(&mut self) {
        self.template_ids.clear();
        self.sort_keys.clear();
        self.pass_types.clear();
        self.flags.clear();
        self.world_rot.clear();
        self.world_pos_scale.clear();
        self.world_bound.clear();
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.template_ids.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.template_ids.is_empty()
    }

    #[allow(clippy::too_many_arguments)]
    #[inline]
    pub fn push_draw(
        &mut self,
        template_id: u32,
        sort_key: u64,
        pass_type: u16,
        flags: u8,
        world_rot: [f32; 9],
        world_pos_scale: [f32; 4],
        world_bound: [f32; 4],
    ) {
        self.template_ids.push(template_id);
        self.sort_keys.push(sort_key);
        self.pass_types.push(pass_type);
        self.flags.push(flags);
        self.world_rot.push(world_rot);
        self.world_pos_scale.push(world_pos_scale);
        self.world_bound.push(world_bound);
    }
}

/// Top-level payload carried inside [`crate::Cmd::NativeScene`].
#[derive(Clone, Debug, PartialEq)]
pub enum SceneOp {
    /// Snapshot the resolved device state and active shader registers of the next reference draw.
    CaptureNext {
        template_id: u32,
        dynamic: DynamicBindings,
        base_sun_diffuse: [f32; 3],
        base_sun_ambient: [f32; 3],
    },
    /// Update a previously captured template's dynamic register bindings after pass setup completes.
    UpdateDynamic {
        template_id: u32,
        dynamic: DynamicBindings,
    },
    /// Clear all cached render-side draw templates.
    InvalidateTemplates,
    /// Retire superseded or failed template IDs to bound render-side memory.
    RetireTemplates(Vec<u32>),
    /// Execute a frame-boundary SoA scene batch through `Prepare -> Queue -> Render`.
    DrawBatch(Box<ExtractedScene>),
}

const OP_CAPTURE_NEXT: u8 = 1;
const OP_INVALIDATE: u8 = 2;
const OP_DRAW_BATCH: u8 = 3;
const OP_UPDATE_DYNAMIC: u8 = 4;
const OP_RETIRE_TEMPLATES: u8 = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SceneDecodeError(&'static str);

impl fmt::Display for SceneDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for SceneDecodeError {}

impl SceneOp {
    /// Encodes this operation into `out` (appended after clearing `out`).
    pub fn encode_into(&self, out: &mut Vec<u8>) {
        out.clear();
        put_u32(out, SCENE_MAGIC);
        match self {
            SceneOp::CaptureNext {
                template_id,
                dynamic,
                base_sun_diffuse,
                base_sun_ambient,
            } => {
                out.push(OP_CAPTURE_NEXT);
                put_u32(out, *template_id);
                put_dynamic(out, dynamic);
                put_f32_slice(out, base_sun_diffuse);
                put_f32_slice(out, base_sun_ambient);
            }
            SceneOp::UpdateDynamic {
                template_id,
                dynamic,
            } => {
                out.push(OP_UPDATE_DYNAMIC);
                put_u32(out, *template_id);
                put_dynamic(out, dynamic);
            }
            SceneOp::InvalidateTemplates => {
                out.push(OP_INVALIDATE);
            }
            SceneOp::RetireTemplates(ids) => {
                out.push(OP_RETIRE_TEMPLATES);
                put_u32(out, ids.len() as u32);
                for &id in ids {
                    put_u32(out, id);
                }
            }
            SceneOp::DrawBatch(scene) => {
                Self::encode_batch_body(scene, out);
            }
        }
    }

    /// Encodes a borrowed [`ExtractedScene`] directly into `out` without taking or boxing it.
    pub fn encode_batch_into(scene: &ExtractedScene, out: &mut Vec<u8>) {
        out.clear();
        // Frame header (~260 B) + per-draw SoA payload (83 B/draw).
        out.reserve(300 + scene.len() * 84);
        put_u32(out, SCENE_MAGIC);
        Self::encode_batch_body(scene, out);
    }

    fn encode_batch_body(scene: &ExtractedScene, out: &mut Vec<u8>) {
        out.push(OP_DRAW_BATCH);
        let f = &scene.frame;
        put_f32_slice(out, &f.view_proj);
        put_f32_slice(out, &f.camera_origin);
        put_f32_slice(out, &f.camera_eye);
        for plane in &f.frustum_planes {
            put_f32_slice(out, plane);
        }
        put_f32_slice(out, &f.fog_params);
        put_f32_slice(out, &f.fog_color);
        put_f32_slice(out, &f.game_times);
        put_f32(out, f.hdr_scale);
        put_f32_slice(out, &f.sun_dir);
        put_f32_slice(out, &f.sun_diffuse_factor);
        put_f32_slice(out, &f.sun_ambient_factor);
        out.push(f.sun_valid);
        out.push(f.frustum_valid);

        let n = scene.len();
        put_u32(out, n as u32);
        for &id in &scene.template_ids {
            put_u32(out, id);
        }
        for &k in &scene.sort_keys {
            put_u64(out, k);
        }
        for &p in &scene.pass_types {
            put_u16(out, p);
        }
        out.extend_from_slice(&scene.flags);
        for rot in &scene.world_rot {
            put_f32_slice(out, rot);
        }
        for ps in &scene.world_pos_scale {
            put_f32_slice(out, ps);
        }
        for b in &scene.world_bound {
            put_f32_slice(out, b);
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.encode_into(&mut out);
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, SceneDecodeError> {
        let mut r = Cursor { bytes, pos: 0 };
        let magic = r.u32()?;
        if magic != SCENE_MAGIC {
            return Err(SceneDecodeError("bad native scene magic"));
        }
        let op = r.u8()?;
        match op {
            OP_CAPTURE_NEXT => {
                let template_id = r.u32()?;
                let dynamic = read_dynamic(&mut r)?;
                let mut base_sun_diffuse = [0.0f32; 3];
                let mut base_sun_ambient = [0.0f32; 3];
                r.f32_slice(&mut base_sun_diffuse)?;
                r.f32_slice(&mut base_sun_ambient)?;
                if !r.at_end() {
                    return Err(SceneDecodeError("trailing bytes in CaptureNext"));
                }
                Ok(SceneOp::CaptureNext {
                    template_id,
                    dynamic,
                    base_sun_diffuse,
                    base_sun_ambient,
                })
            }
            OP_UPDATE_DYNAMIC => {
                let template_id = r.u32()?;
                let dynamic = read_dynamic(&mut r)?;
                if !r.at_end() {
                    return Err(SceneDecodeError("trailing bytes in UpdateDynamic"));
                }
                Ok(SceneOp::UpdateDynamic {
                    template_id,
                    dynamic,
                })
            }
            OP_INVALIDATE => {
                if !r.at_end() {
                    return Err(SceneDecodeError("trailing bytes in InvalidateTemplates"));
                }
                Ok(SceneOp::InvalidateTemplates)
            }
            OP_RETIRE_TEMPLATES => {
                let n = r.u32()? as usize;
                let mut ids = Vec::with_capacity(n.min(4096));
                for _ in 0..n {
                    ids.push(r.u32()?);
                }
                if !r.at_end() {
                    return Err(SceneDecodeError("trailing bytes in RetireTemplates"));
                }
                Ok(SceneOp::RetireTemplates(ids))
            }
            OP_DRAW_BATCH => {
                let mut frame = FrameSceneData::default();
                r.f32_slice(&mut frame.view_proj)?;
                r.f32_slice(&mut frame.camera_origin)?;
                r.f32_slice(&mut frame.camera_eye)?;
                for plane in &mut frame.frustum_planes {
                    r.f32_slice(plane)?;
                }
                r.f32_slice(&mut frame.fog_params)?;
                r.f32_slice(&mut frame.fog_color)?;
                r.f32_slice(&mut frame.game_times)?;
                frame.hdr_scale = r.f32()?;
                r.f32_slice(&mut frame.sun_dir)?;
                r.f32_slice(&mut frame.sun_diffuse_factor)?;
                r.f32_slice(&mut frame.sun_ambient_factor)?;
                frame.sun_valid = r.u8()?;
                frame.frustum_valid = r.u8()?;

                let n = r.u32()? as usize;
                // Bound allocation against remaining payload size (each draw needs >= 83 bytes).
                if n.saturating_mul(83) > r.remaining() {
                    return Err(SceneDecodeError("draw count exceeds payload size"));
                }
                let mut scene = ExtractedScene::with_capacity(n);
                scene.frame = frame;
                for _ in 0..n {
                    scene.template_ids.push(r.u32()?);
                }
                for _ in 0..n {
                    scene.sort_keys.push(r.u64()?);
                }
                for _ in 0..n {
                    scene.pass_types.push(r.u16()?);
                }
                scene.flags.extend_from_slice(r.take(n)?);
                for _ in 0..n {
                    let mut rot = [0.0f32; 9];
                    r.f32_slice(&mut rot)?;
                    scene.world_rot.push(rot);
                }
                for _ in 0..n {
                    let mut ps = [0.0f32; 4];
                    r.f32_slice(&mut ps)?;
                    scene.world_pos_scale.push(ps);
                }
                for _ in 0..n {
                    let mut b = [0.0f32; 4];
                    r.f32_slice(&mut b)?;
                    scene.world_bound.push(b);
                }
                if !r.at_end() {
                    return Err(SceneDecodeError("trailing bytes in DrawBatch"));
                }
                Ok(SceneOp::DrawBatch(Box::new(scene)))
            }
            _ => Err(SceneDecodeError("unknown native scene op")),
        }
    }
}

/// Validates a raw [`crate::Cmd::NativeScene`] payload without allocating.
pub fn validate(bytes: &[u8]) -> Result<(), String> {
    SceneOp::decode(bytes)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[inline]
fn put_dynamic(out: &mut Vec<u8>, dynamic: &DynamicBindings) {
    put_u16(out, dynamic.wvp_vs_reg);
    put_u16(out, dynamic.eye_vs_reg);
    put_u16(out, dynamic.eye_ps_reg);
    put_u16(out, dynamic.eye_dir_vs_reg);
    put_u16(out, dynamic.eye_dir_ps_reg);
    put_u16(out, dynamic.shadow_proj_vs_reg);
    put_u16(out, dynamic.fog_vs_reg);
    put_u16(out, dynamic.fog_ps_reg);
    put_u16(out, dynamic.fog_col_vs_reg);
    put_u16(out, dynamic.fog_col_ps_reg);
    put_u16(out, dynamic.time_vs_reg);
    put_u16(out, dynamic.time_ps_reg);
    put_u16(out, dynamic.light0_dir_vs_reg);
    put_u16(out, dynamic.light0_dir_ps_reg);
    put_u16(out, dynamic.light0_col_ps_reg);
    put_u16(out, dynamic.ambient_ps_reg);
    put_u16(out, dynamic.flags);
}

fn read_dynamic(r: &mut Cursor<'_>) -> Result<DynamicBindings, SceneDecodeError> {
    Ok(DynamicBindings {
        wvp_vs_reg: r.u16()?,
        eye_vs_reg: r.u16()?,
        eye_ps_reg: r.u16()?,
        eye_dir_vs_reg: r.u16()?,
        eye_dir_ps_reg: r.u16()?,
        shadow_proj_vs_reg: r.u16()?,
        fog_vs_reg: r.u16()?,
        fog_ps_reg: r.u16()?,
        fog_col_vs_reg: r.u16()?,
        fog_col_ps_reg: r.u16()?,
        time_vs_reg: r.u16()?,
        time_ps_reg: r.u16()?,
        light0_dir_vs_reg: r.u16()?,
        light0_dir_ps_reg: r.u16()?,
        light0_col_ps_reg: r.u16()?,
        ambient_ps_reg: r.u16()?,
        flags: r.u16()?,
    })
}

#[inline]
fn put_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}

#[inline]
fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

#[inline]
fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

#[inline]
fn put_f32(out: &mut Vec<u8>, v: f32) {
    out.extend_from_slice(&v.to_bits().to_le_bytes());
}

#[inline]
fn put_f32_slice(out: &mut Vec<u8>, vals: &[f32]) {
    for &v in vals {
        put_f32(out, v);
    }
}

struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }

    fn at_end(&self) -> bool {
        self.pos == self.bytes.len()
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], SceneDecodeError> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or(SceneDecodeError("payload cursor overflow"))?;
        if end > self.bytes.len() {
            return Err(SceneDecodeError("truncated native scene payload"));
        }
        let s = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    fn u8(&mut self) -> Result<u8, SceneDecodeError> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, SceneDecodeError> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn u32(&mut self) -> Result<u32, SceneDecodeError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn u64(&mut self) -> Result<u64, SceneDecodeError> {
        let b = self.take(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn f32(&mut self) -> Result<f32, SceneDecodeError> {
        Ok(f32::from_bits(self.u32()?))
    }

    fn f32_slice(&mut self, dst: &mut [f32]) -> Result<(), SceneDecodeError> {
        for v in dst {
            *v = self.f32()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scene_ops_round_trip_cleanly() {
        let cap = SceneOp::CaptureNext {
            template_id: 42,
            dynamic: DynamicBindings {
                wvp_vs_reg: 0,
                eye_vs_reg: 9,
                eye_ps_reg: 5,
                fog_vs_reg: 14,
                ..Default::default()
            },
            base_sun_diffuse: [1.0, 0.9, 0.8],
            base_sun_ambient: [0.3, 0.3, 0.3],
        };
        assert_eq!(SceneOp::decode(&cap.encode()), Ok(cap));

        let inv = SceneOp::InvalidateTemplates;
        assert_eq!(SceneOp::decode(&inv.encode()), Ok(inv));

        let ret = SceneOp::RetireTemplates(vec![11, 22, 33]);
        assert_eq!(SceneOp::decode(&ret.encode()), Ok(ret));

        let mut scene = ExtractedScene::with_capacity(2);
        scene.frame.view_proj[0] = 1.5;
        scene.frame.camera_origin = [10.0, 20.0, 30.0];
        scene.frame.camera_eye = [10.0, 20.0, 31.0];
        scene.frame.hdr_scale = 1.25;
        scene.frame.frustum_valid = 1;
        scene.push_draw(
            7,
            0x1234_5678_9abc_def0,
            0x2a,
            DRAW_STATIC_OPAQUE | DRAW_HAS_TRANSFORM,
            [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0],
            [1.0, 2.0, 3.0, 1.0],
            [1.0, 2.0, 3.0, 5.0],
        );
        let batch = SceneOp::DrawBatch(Box::new(scene));
        assert_eq!(SceneOp::decode(&batch.encode()), Ok(batch));
    }

    #[test]
    fn corrupt_or_truncated_payload_is_rejected() {
        assert!(SceneOp::decode(&[]).is_err());
        assert!(SceneOp::decode(&[0, 1, 2, 3, 4]).is_err());
        let mut bytes = SceneOp::InvalidateTemplates.encode();
        bytes.push(0);
        assert!(SceneOp::decode(&bytes).is_err());
    }
}
