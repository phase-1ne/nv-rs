//! Render-thread `Prepare -> Queue -> Render` execution for `Cmd::NativeScene`.
//!
//! Cold draws capture a resolved [`NativeTemplate`] directly from `DrawPacket` + active shader
//! registers. Warm frames receive a compact 64-bit SoA [`ExtractedScene`], compute dynamic
//! camera/transform/eye/fog/time constants in native 64-bit Rust (`Prepare`), apply frustum
//! culling and 64-bit sort-key bucketing (`Queue`), and submit directly to [`Device::execute_draw`]
//! (`Render`) while leaving `Device::st` and `Device::regs` intact for reference draws.

use super::{Device, DrawPacket, Handle};
use crate::native_tier::{cull_cpu, sort_draw_indices, CullInstance, CullUniforms, SortKey};
use d3d9_stream::scene::{
    DynamicBindings, ExtractedScene, FrameSceneData, SceneOp, DRAW_ALPHA, DRAW_DIR_LIGHT0,
    DRAW_HAS_TRANSFORM, DRAW_PASS_244, DRAW_PASS_FC, DRAW_STATIC_OPAQUE, NONE_REG, SUN_COLOR_VALID,
    SUN_DIR_VALID,
};
use std::sync::Arc;

/// Snapshot of a resolved draw captured on first sight of a `(geometry, pass_type, shader)` key.
pub(super) struct NativeTemplate {
    pub(super) packet: DrawPacket,
    pub(super) dynamic: DynamicBindings,
    pub(super) base_sun_diffuse: [f32; 3],
    pub(super) base_sun_ambient: [f32; 3],
    /// Active vertex/pixel float register slices (`0..fregs*16`) snapshotted at cold draw time.
    pub(super) vsf: Box<[u8]>,
    pub(super) psf: Box<[u8]>,
    pub(super) vsi: [[u32; 4]; 16],
    pub(super) psi: [[u32; 4]; 16],
    pub(super) vsb: [u32; 16],
    pub(super) psb: [u32; 16],
    /// D3D9 handles referenced by this template (used to invalidate on `Cmd::Destroy`).
    pub(super) handles: Vec<Handle>,
}

/// Saved snapshot of `Device::regs` restored after a `DrawBatch` so reference draws never see
/// register state mutated by native scene execution.
struct SavedRegs {
    vsf: Box<[u8; 4096]>,
    psf: Box<[u8; 4096]>,
    vsi: [[u32; 4]; 16],
    psi: [[u32; 4]; 16],
    vsb: [u32; 16],
    psb: [u32; 16],
    header: super::store::HeaderInputs,
    header_gen: u64,
}

impl Device {
    /// Handles [`d3d9_stream::Cmd::NativeScene`]: template capture tags, invalidation, and
    /// full `Prepare -> Queue -> Render` execution of an [`ExtractedScene`].
    pub(crate) fn native_scene(&mut self, bytes: &[u8]) {
        let op = match SceneOp::decode(bytes) {
            Ok(op) => op,
            Err(e) => {
                self.warn(format!("native scene decode failed: {e}"));
                return;
            }
        };
        match op {
            SceneOp::CaptureNext {
                template_id,
                dynamic,
                base_sun_diffuse,
                base_sun_ambient,
            } => {
                self.capture_next =
                    Some((template_id, dynamic, base_sun_diffuse, base_sun_ambient));
            }
            SceneOp::UpdateDynamic {
                template_id,
                dynamic,
            } => {
                // If the cold pass emitted zero draws, disarm `capture_next` so no later draw is
                // poisoned by this template ID.
                if self
                    .capture_next
                    .as_ref()
                    .is_some_and(|(id, _, _, _)| *id == template_id)
                {
                    self.capture_next = None;
                }
                if let Some(existing) = self.native_templates.get_mut(&template_id) {
                    if let Some(tpl) = Arc::get_mut(existing) {
                        tpl.dynamic = dynamic;
                    }
                }
            }
            SceneOp::InvalidateTemplates => {
                self.clear_native_templates();
            }
            SceneOp::RetireTemplates(ids) => {
                for id in ids {
                    if self
                        .capture_next
                        .as_ref()
                        .is_some_and(|(armed, _, _, _)| *armed == id)
                    {
                        self.capture_next = None;
                    }
                    self.remove_native_template(id);
                }
            }
            SceneOp::DrawBatch(scene) => {
                self.execute_native_scene(&scene);
            }
        }
    }

    /// Captures the resolved [`DrawPacket`] and register banks of the current draw when
    /// `CaptureNext` armed [`Device::capture_next`].
    pub(super) fn maybe_capture_template(&mut self, packet: &DrawPacket) {
        let Some((template_id, dynamic, base_sun_diffuse, base_sun_ambient)) =
            self.capture_next.take()
        else {
            return;
        };
        let mut handles = Vec::with_capacity(12);
        let b = self.b();
        for &h in &b.bound.shaders {
            if h != 0 {
                handles.push(h);
            }
        }
        if b.bound.declaration != 0 && b.bound.declaration != super::UNKNOWN {
            handles.push(b.bound.declaration);
        }
        if packet.sources.bound_indices != 0 {
            handles.push(packet.sources.bound_indices);
        }
        for &(h, _, _) in &packet.sources.bound_streams {
            if h != 0 {
                handles.push(h);
            }
        }
        for &h in &b.bound.textures {
            if h != 0 {
                handles.push(h);
            }
        }
        handles.sort_unstable();
        handles.dedup();

        // Remove any prior handle back-links for this template id.
        self.remove_native_template(template_id);
        for &h in &handles {
            self.native_template_handles
                .entry(h)
                .or_default()
                .push(template_id);
        }
        let vsf_len = (packet.block.vs.fregs as usize)
            .saturating_mul(16)
            .min(4096);
        let psf_len = (packet.block.ps.fregs as usize)
            .saturating_mul(16)
            .min(4096);
        let tpl = Arc::new(NativeTemplate {
            packet: packet.clone(),
            dynamic,
            base_sun_diffuse,
            base_sun_ambient,
            vsf: self.regs.vsf[..vsf_len].to_vec().into_boxed_slice(),
            psf: self.regs.psf[..psf_len].to_vec().into_boxed_slice(),
            vsi: self.regs.vsi,
            psi: self.regs.psi,
            vsb: self.regs.vsb,
            psb: self.regs.psb,
            handles,
        });
        self.native_templates.insert(template_id, tpl);
    }

    pub(super) fn invalidate_native_templates_for_handle(&mut self, handle: Handle) {
        if let Some(ids) = self.native_template_handles.remove(&handle) {
            for id in ids {
                self.native_templates.remove(&id);
            }
        }
    }

    pub(super) fn clear_native_templates(&mut self) {
        self.native_templates.clear();
        self.native_template_handles.clear();
        self.capture_next = None;
    }

    fn remove_native_template(&mut self, id: u32) {
        if let Some(old) = self.native_templates.remove(&id) {
            for &h in &old.handles {
                if let Some(list) = self.native_template_handles.get_mut(&h) {
                    list.retain(|&x| x != id);
                }
            }
        }
    }

    /// Runs `Prepare -> Queue -> Render` for one [`ExtractedScene`] batch without modifying
    /// `Device::st` or leaking register state into subsequent reference draws.
    fn execute_native_scene(&mut self, scene: &ExtractedScene) {
        let count = scene.len();
        if count == 0 {
            return;
        }
        if self.listed_new {
            self.prepare_listed();
        }

        // Stage 3 (Queue): frustum culling on static opaque instances + 64-bit sort-key bucketing
        // across contiguous opaque runs (preserving exact order for alpha and non-opaque spans).
        let mut visible = vec![true; count];
        if scene.frame.frustum_valid != 0 {
            let mut cull_in = Vec::new();
            let mut cull_idx = Vec::new();
            for (i, &fl) in scene.flags.iter().enumerate() {
                if fl & DRAW_STATIC_OPAQUE != 0 && scene.world_bound[i][3] > 0.0 {
                    cull_in.push(CullInstance {
                        sphere: scene.world_bound[i],
                        index_count: 1,
                        first_index: 0,
                        base_vertex: 0,
                        first_instance: i as u32,
                    });
                    cull_idx.push(i);
                }
            }
            if !cull_in.is_empty() {
                let uniforms = CullUniforms {
                    planes: scene.frame.frustum_planes,
                    ..Default::default()
                };
                let mut cull_out = Vec::new();
                cull_cpu(&uniforms, &cull_in, &mut cull_out);
                for (k, arg) in cull_out.iter().enumerate() {
                    if arg.instance_count == 0 {
                        visible[cull_idx[k]] = false;
                    }
                }
            }
        }

        // Build execution order: sort contiguous static-opaque runs by 64-bit SortKey only when
        // each resolved template satisfies the executor's opaque ordering contract
        // (`Device::hold_states` + identical `Device::colour_channels` + no occlusion query).
        let mut order: Vec<u32> = Vec::with_capacity(count);
        let mut run_keys: Vec<SortKey> = Vec::new();
        let mut run_indices: Vec<u32> = Vec::new();
        let mut run_sorted: Vec<u32> = Vec::new();
        let sortable_channels = |this: &Device, idx: usize| -> Option<u32> {
            if this.counting.is_some()
                || (scene.flags[idx] & DRAW_STATIC_OPAQUE == 0)
                || (scene.flags[idx] & DRAW_ALPHA != 0)
            {
                return None;
            }
            let tpl = this.native_templates.get(&scene.template_ids[idx])?;
            let block = &tpl.packet.block;
            let (opaque_states, _) = Device::hold_states(&block.key.states);
            if !opaque_states {
                return None;
            }
            Device::colour_channels(
                &block.key.colours,
                u32::from(block.ps.sig.colours),
                &block.key.states,
            )
        };
        let mut i = 0usize;
        while i < count {
            if !visible[i] {
                i += 1;
                continue;
            }
            let Some(run_ch) = sortable_channels(self, i) else {
                order.push(i as u32);
                i += 1;
                continue;
            };
            run_keys.clear();
            run_indices.clear();
            while i < count {
                if !visible[i] {
                    i += 1;
                    continue;
                }
                if sortable_channels(self, i) != Some(run_ch) {
                    break;
                }
                run_keys.push(SortKey(scene.sort_keys[i]));
                run_indices.push(i as u32);
                i += 1;
            }
            sort_draw_indices(&run_keys, &mut run_sorted);
            for &local_idx in &run_sorted {
                order.push(run_indices[local_idx as usize]);
            }
        }

        // Save Device::regs so reference draws after this batch see identical register state.
        let saved = SavedRegs {
            vsf: self.regs.vsf.clone(),
            psf: self.regs.psf.clone(),
            vsi: self.regs.vsi,
            psi: self.regs.psi,
            vsb: self.regs.vsb,
            psb: self.regs.psb,
            header: self.regs.header,
            header_gen: self.regs.header_gen,
        };

        // Stage 2 (Prepare) + Stage 4 (Render): materialize dynamic constants into self.regs
        // and submit each resolved template DrawPacket directly to execute_draw.
        let mut last_tpl_id = u32::MAX;
        for &idx_u32 in &order {
            let idx = idx_u32 as usize;
            let tpl_id = scene.template_ids[idx];
            let Some(tpl) = self.native_templates.get(&tpl_id).cloned() else {
                continue;
            };
            let vlen = tpl.vsf.len();
            let plen = tpl.psf.len();
            if tpl_id != last_tpl_id {
                if vlen > 0 {
                    self.regs.vsf[..vlen].copy_from_slice(&tpl.vsf);
                }
                if plen > 0 {
                    self.regs.psf[..plen].copy_from_slice(&tpl.psf);
                }
                if self.regs.vsi != tpl.vsi || self.regs.vsb != tpl.vsb {
                    self.regs.vsi = tpl.vsi;
                    self.regs.vsb = tpl.vsb;
                    self.regs.header_dirty[0] = true;
                }
                if self.regs.psi != tpl.psi || self.regs.psb != tpl.psb {
                    self.regs.psi = tpl.psi;
                    self.regs.psb = tpl.psb;
                    self.regs.header_dirty[1] = true;
                }
                self.regs.dirty = [true; 2];
                last_tpl_id = tpl_id;
            } else if tpl.dynamic.light0_col_ps_reg != NONE_REG && plen > 0 {
                let off = usize::from(tpl.dynamic.light0_col_ps_reg) * 16;
                if off + 16 <= plen {
                    self.regs.psf[off..off + 16].copy_from_slice(&tpl.psf[off..off + 16]);
                }
            }
            apply_dynamic_constants(
                &scene.frame,
                &tpl.dynamic,
                &tpl.base_sun_diffuse,
                &tpl.base_sun_ambient,
                scene.flags[idx],
                &scene.world_rot[idx],
                &scene.world_pos_scale[idx],
                tpl.vsf.len(),
                tpl.psf.len(),
                &mut self.regs.vsf,
                &mut self.regs.psf,
                &mut self.regs.dirty,
            );
            // Stage compact per-instance transform bytes in NativeTier::staging when enabled.
            if let Some(tier) = self.native_tier.as_mut() {
                let mut stub = [0u8; 16];
                for (k, &v) in scene.world_pos_scale[idx].iter().enumerate() {
                    stub[4 * k..4 * k + 4].copy_from_slice(&v.to_le_bytes());
                }
                let _ = tier.staging.push_aligned(&stub);
            }
            self.execute_draw(&tpl.packet, None);
        }

        // Restore Device::regs cleanly so Device::st and subsequent reference draws stay exact.
        self.regs.vsf = saved.vsf;
        self.regs.psf = saved.psf;
        self.regs.vsi = saved.vsi;
        self.regs.psi = saved.psi;
        self.regs.vsb = saved.vsb;
        self.regs.psb = saved.psb;
        self.regs.header = saved.header;
        self.regs.header_gen = saved.header_gen;
        self.regs.dirty = [true; 2];
        self.regs.header_dirty = [true; 2];
    }
}

/// Pure 64-bit native Rust `Prepare` math matching `accumulator::make_matrix`,
/// `D3DXMatrixMultiplyTranspose`, `dispatch::math::inverse_4x4`, `geometry::eye_pos`,
/// and `geometry::shadow_proj`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_dynamic_constants(
    frame: &FrameSceneData,
    dyn_bind: &DynamicBindings,
    base_sun_diffuse: &[f32; 3],
    base_sun_ambient: &[f32; 3],
    flags: u8,
    rot: &[f32; 9],
    pos_scale: &[f32; 4],
    vsf_limit: usize,
    psf_limit: usize,
    vsf: &mut [u8; 4096],
    psf: &mut [u8; 4096],
    dirty: &mut [bool; 2],
) {
    let has_xform = flags & DRAW_HAS_TRANSFORM != 0;
    if has_xform && dyn_bind.wvp_vs_reg != NONE_REG {
        let world = make_world_matrix(rot, pos_scale, &frame.camera_origin);
        let wvp_t = mat4_mul_transpose(&world, &frame.view_proj);
        write_reg_mat4(vsf, vsf_limit, dyn_bind.wvp_vs_reg, &wvp_t);
        dirty[0] = true;
    }

    let need_inv = has_xform
        && ((dyn_bind.eye_vs_reg != NONE_REG || dyn_bind.eye_ps_reg != NONE_REG)
            && !((flags & DRAW_PASS_244 != 0) || (dyn_bind.flags & 1 != 0))
            || ((dyn_bind.light0_dir_vs_reg != NONE_REG
                || dyn_bind.light0_dir_ps_reg != NONE_REG)
                && (frame.sun_valid & SUN_DIR_VALID != 0)
                && (flags & (DRAW_DIR_LIGHT0 | DRAW_PASS_FC) != 0)));
    let inv_m = if need_inv {
        inverse_transform_4x4(rot, pos_scale)
    } else {
        [0.0; 16]
    };

    if has_xform && (dyn_bind.eye_vs_reg != NONE_REG || dyn_bind.eye_ps_reg != NONE_REG) {
        let (eye_vec, eye_dir) = if (flags & DRAW_PASS_244 != 0) || (dyn_bind.flags & 1 != 0) {
            let mut dx = frame.camera_eye[0] - pos_scale[0];
            let mut dy = frame.camera_eye[1] - pos_scale[1];
            let mut dz = frame.camera_eye[2] - pos_scale[2];
            let len = (dx * dx + dy * dy + dz * dz).sqrt();
            if len > 1e-6 {
                let inv = 1.0 / len;
                dx *= inv;
                dy *= inv;
                dz *= inv;
            } else {
                dx = 0.0;
                dy = 0.0;
                dz = 0.0;
            }
            let shifted = [
                frame.camera_eye[0] - frame.camera_origin[0],
                frame.camera_eye[1] - frame.camera_origin[1],
                frame.camera_eye[2] - frame.camera_origin[2],
                1.0,
            ];
            (shifted, Some([dx, dy, dz, 0.0]))
        } else {
            let transformed = vec3_transform_coord(&frame.camera_eye, &inv_m);
            (
                [transformed[0], transformed[1], transformed[2], pos_scale[3]],
                None,
            )
        };
        if dyn_bind.eye_vs_reg != NONE_REG {
            write_reg_vec4(vsf, vsf_limit, dyn_bind.eye_vs_reg, &eye_vec);
            dirty[0] = true;
        }
        if dyn_bind.eye_ps_reg != NONE_REG {
            write_reg_vec4(psf, psf_limit, dyn_bind.eye_ps_reg, &eye_vec);
            dirty[1] = true;
        }
        if let Some(dir) = eye_dir {
            if dyn_bind.eye_dir_vs_reg != NONE_REG {
                write_reg_vec4(vsf, vsf_limit, dyn_bind.eye_dir_vs_reg, &dir);
                dirty[0] = true;
            }
            if dyn_bind.eye_dir_ps_reg != NONE_REG {
                write_reg_vec4(psf, psf_limit, dyn_bind.eye_dir_ps_reg, &dir);
                dirty[1] = true;
            }
        }
    }

    if has_xform
        && (dyn_bind.light0_dir_vs_reg != NONE_REG || dyn_bind.light0_dir_ps_reg != NONE_REG)
        && (frame.sun_valid & SUN_DIR_VALID != 0)
        && (flags & (DRAW_DIR_LIGHT0 | DRAW_PASS_FC) != 0)
    {
        let out = if flags & DRAW_PASS_FC != 0 {
            // `accumulator::set_light_direction` (`00b7c7b0`): transform `-dir` by `inv_m` as normal.
            let neg = [-frame.sun_dir[0], -frame.sun_dir[1], -frame.sun_dir[2]];
            vec3_transform_normal(&neg, &inv_m)
        } else {
            // `lighting::light_setup` + `geometry::lights_now`: unitize `dir`, transform `-dir`, normalize.
            let u = normalize3(&frame.sun_dir);
            let neg = [-u[0], -u[1], -u[2]];
            let t = vec3_transform_normal(&neg, &inv_m);
            normalize3(&t)
        };
        if dyn_bind.light0_dir_vs_reg != NONE_REG {
            let prev_w = read_reg_w(vsf, dyn_bind.light0_dir_vs_reg);
            write_reg_vec4(
                vsf,
                vsf_limit,
                dyn_bind.light0_dir_vs_reg,
                &[out[0], out[1], out[2], prev_w],
            );
            dirty[0] = true;
        }
        if dyn_bind.light0_dir_ps_reg != NONE_REG {
            let prev_w = read_reg_w(psf, dyn_bind.light0_dir_ps_reg);
            write_reg_vec4(
                psf,
                psf_limit,
                dyn_bind.light0_dir_ps_reg,
                &[out[0], out[1], out[2], prev_w],
            );
            dirty[1] = true;
        }
    }

    if (frame.sun_valid & SUN_COLOR_VALID != 0) && (flags & DRAW_DIR_LIGHT0 != 0) {
        if dyn_bind.light0_col_ps_reg != NONE_REG {
            scale_reg_rgb(
                psf,
                psf_limit,
                dyn_bind.light0_col_ps_reg,
                &frame.sun_diffuse_factor,
                base_sun_diffuse,
            );
            dirty[1] = true;
        }
        if dyn_bind.ambient_ps_reg != NONE_REG {
            scale_reg_rgb(
                psf,
                psf_limit,
                dyn_bind.ambient_ps_reg,
                &frame.sun_ambient_factor,
                base_sun_ambient,
            );
            dirty[1] = true;
        }
    }

    if has_xform && dyn_bind.shadow_proj_vs_reg != NONE_REG {
        let sp = [
            rot[0],
            rot[1],
            rot[2],
            pos_scale[0],
            rot[3],
            rot[4],
            rot[5],
            pos_scale[1],
            rot[6],
            rot[7],
            rot[8],
            pos_scale[2],
            0.0,
            0.0,
            0.0,
            pos_scale[3],
        ];
        write_reg_mat4(vsf, vsf_limit, dyn_bind.shadow_proj_vs_reg, &sp);
        dirty[0] = true;
    }

    if dyn_bind.fog_vs_reg != NONE_REG {
        write_reg_vec4(vsf, vsf_limit, dyn_bind.fog_vs_reg, &frame.fog_params);
        dirty[0] = true;
    }
    if dyn_bind.fog_ps_reg != NONE_REG {
        write_reg_vec4(psf, psf_limit, dyn_bind.fog_ps_reg, &frame.fog_params);
        dirty[1] = true;
    }
    if dyn_bind.fog_col_vs_reg != NONE_REG {
        let prev_w = read_reg_w(vsf, dyn_bind.fog_col_vs_reg);
        write_reg_vec4(
            vsf,
            vsf_limit,
            dyn_bind.fog_col_vs_reg,
            &[
                frame.fog_color[0],
                frame.fog_color[1],
                frame.fog_color[2],
                prev_w,
            ],
        );
        dirty[0] = true;
    }
    if dyn_bind.fog_col_ps_reg != NONE_REG {
        let prev_w = read_reg_w(psf, dyn_bind.fog_col_ps_reg);
        write_reg_vec4(
            psf,
            psf_limit,
            dyn_bind.fog_col_ps_reg,
            &[
                frame.fog_color[0],
                frame.fog_color[1],
                frame.fog_color[2],
                prev_w,
            ],
        );
        dirty[1] = true;
    }
    if dyn_bind.time_vs_reg != NONE_REG {
        write_reg_vec4(vsf, vsf_limit, dyn_bind.time_vs_reg, &frame.game_times);
        dirty[0] = true;
    }
    if dyn_bind.time_ps_reg != NONE_REG {
        write_reg_vec4(psf, psf_limit, dyn_bind.time_ps_reg, &frame.game_times);
        dirty[1] = true;
    }
}

/// Exact `f64`-rounded world matrix matching `accumulator::make_matrix` (`00b71a40`).
#[inline]
pub(crate) fn make_world_matrix(
    rot: &[f32; 9],
    pos_scale: &[f32; 4],
    origin: &[f32; 3],
) -> [f32; 16] {
    let scale = f64::from(pos_scale[3]);
    let mut out = [0.0f32; 16];
    for row in 0..3usize {
        for col in 0..3usize {
            out[4 * row + col] = (f64::from(rot[row + 3 * col]) * scale) as f32;
        }
        out[4 * row + 3] = 0.0;
    }
    for i in 0..3usize {
        out[12 + i] = (f64::from(pos_scale[i]) - f64::from(origin[i])) as f32;
    }
    out[15] = 1.0;
    out
}

/// Row-major `transpose(a * b)` matching `D3DXMatrixMultiplyTranspose`.
#[inline]
pub(crate) fn mat4_mul_transpose(a: &[f32; 16], b: &[f32; 16]) -> [f32; 16] {
    let mut out = [0.0f32; 16];
    for r in 0..4usize {
        let a0 = a[4 * r];
        let a1 = a[4 * r + 1];
        let a2 = a[4 * r + 2];
        let a3 = a[4 * r + 3];
        for c in 0..4usize {
            out[4 * c + r] = a0 * b[c] + a1 * b[4 + c] + a2 * b[8 + c] + a3 * b[12 + c];
        }
    }
    out
}

/// Exact inverse 4x4 matrix matching `dispatch::math::inverse_4x4` (`00c4c2d0`, unskinned).
#[inline]
pub(crate) fn inverse_transform_4x4(rot: &[f32; 9], pos_scale: &[f32; 4]) -> [f32; 16] {
    let inv_s = 1.0f32 / pos_scale[3];
    // Transpose of rot: t_rot[r*3 + c] = rot[c*3 + r].
    let neg_t = [-pos_scale[0], -pos_scale[1], -pos_scale[2]];
    let mut inv_t = [0.0f32; 3];
    for r in 0..3usize {
        let rotated = rot[r] * neg_t[0] + rot[3 + r] * neg_t[1] + rot[6 + r] * neg_t[2];
        inv_t[r] = rotated * inv_s;
    }
    let mut out = [0.0f32; 16];
    for col in 0..3usize {
        for row in 0..3usize {
            // t_rot[row*3 + col] = rot[col*3 + row].
            out[col * 4 + row] = rot[col * 3 + row] * inv_s;
        }
        out[col * 4 + 3] = 0.0;
    }
    out[12] = inv_t[0];
    out[13] = inv_t[1];
    out[14] = inv_t[2];
    out[15] = 1.0;
    out
}

/// Row-vector `D3DXVec3TransformCoord(v, m)`.
#[inline]
pub(crate) fn vec3_transform_coord(v: &[f32; 3], m: &[f32; 16]) -> [f32; 3] {
    let x = v[0] * m[0] + v[1] * m[4] + v[2] * m[8] + m[12];
    let y = v[0] * m[1] + v[1] * m[5] + v[2] * m[9] + m[13];
    let z = v[0] * m[2] + v[1] * m[6] + v[2] * m[10] + m[14];
    let w = v[0] * m[3] + v[1] * m[7] + v[2] * m[11] + m[15];
    if w != 0.0 && w != 1.0 {
        let inv = 1.0 / w;
        [x * inv, y * inv, z * inv]
    } else {
        [x, y, z]
    }
}

/// Row-vector `D3DXVec3TransformNormal(v, m)`.
#[inline]
pub(crate) fn vec3_transform_normal(v: &[f32; 3], m: &[f32; 16]) -> [f32; 3] {
    [
        v[0] * m[0] + v[1] * m[4] + v[2] * m[8],
        v[0] * m[1] + v[1] * m[5] + v[2] * m[9],
        v[0] * m[2] + v[1] * m[6] + v[2] * m[10],
    ]
}

#[inline]
fn normalize3(v: &[f32; 3]) -> [f32; 3] {
    let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if len > 1e-6 {
        let inv = 1.0 / len;
        [v[0] * inv, v[1] * inv, v[2] * inv]
    } else {
        [0.0, 0.0, 0.0]
    }
}

#[inline]
fn scale_reg_rgb(bank: &mut [u8; 4096], limit: usize, reg: u16, cur: &[f32; 3], base: &[f32; 3]) {
    let offset = usize::from(reg) * 16;
    if offset + 12 > limit.min(bank.len()) {
        return;
    }
    for k in 0..3usize {
        let b = base[k];
        let c = cur[k];
        if b > 1e-6 && c != b {
            let slot = offset + 4 * k;
            let orig = f32::from_le_bytes(bank[slot..slot + 4].try_into().unwrap());
            let scaled = orig * (c / b);
            bank[slot..slot + 4].copy_from_slice(&scaled.to_le_bytes());
        }
    }
}

#[inline]
fn read_reg_w(bank: &[u8; 4096], reg: u16) -> f32 {
    let base = usize::from(reg) * 16 + 12;
    if base + 4 <= bank.len() {
        f32::from_le_bytes(bank[base..base + 4].try_into().unwrap())
    } else {
        0.0
    }
}

#[inline]
fn write_reg_vec4(bank: &mut [u8; 4096], limit: usize, reg: u16, v: &[f32; 4]) {
    let base = usize::from(reg) * 16;
    if base + 16 <= limit.min(bank.len()) {
        for (k, &f) in v.iter().enumerate() {
            bank[base + 4 * k..base + 4 * k + 4].copy_from_slice(&f.to_le_bytes());
        }
    }
}

#[inline]
fn write_reg_mat4(bank: &mut [u8; 4096], limit: usize, reg: u16, m: &[f32; 16]) {
    let base = usize::from(reg) * 16;
    if base + 64 <= limit.min(bank.len()) {
        for (k, &f) in m.iter().enumerate() {
            bank[base + 4 * k..base + 4 * k + 4].copy_from_slice(&f.to_le_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_vec4(bank: &[u8; 4096], reg: u16) -> [f32; 4] {
        let base = usize::from(reg) * 16;
        std::array::from_fn(|k| {
            f32::from_le_bytes(bank[base + 4 * k..base + 4 * k + 4].try_into().unwrap())
        })
    }

    #[test]
    fn world_matrix_and_inverse_transform_round_trip_eye_position() {
        // 90-degree Z rotation, translation (10, 20, 30), scale 2.0.
        let rot = [0.0, -1.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0];
        let pos_scale = [10.0, 20.0, 30.0, 2.0];
        let origin = [10.0, 20.0, 30.0];
        let world = make_world_matrix(&rot, &pos_scale, &origin);
        assert_eq!(world[12..16], [0.0, 0.0, 0.0, 1.0]);

        // Eye at world (12, 24, 36): in local space, delta=(2,4,6), R^T*delta=(4,-2,6), /2=(2,-1,3).
        let inv = inverse_transform_4x4(&rot, &pos_scale);
        let eye_local = vec3_transform_coord(&[12.0, 24.0, 36.0], &inv);
        assert!((eye_local[0] - 2.0).abs() < 1e-5);
        assert!((eye_local[1] - (-1.0)).abs() < 1e-5);
        assert!((eye_local[2] - 3.0).abs() < 1e-5);
    }

    #[test]
    fn apply_dynamic_constants_writes_wvp_eye_fog_and_time_slots() {
        let frame = FrameSceneData {
            view_proj: [
                1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
            ],
            camera_origin: [1.0, 2.0, 3.0],
            camera_eye: [4.0, 6.0, 8.0],
            fog_params: [10.0, 500.0, 1.0, 0.5],
            fog_color: [0.2, 0.3, 0.4, 1.0],
            game_times: [12.5, 0.0, 0.0, 0.0],
            ..Default::default()
        };

        let dyn_bind = DynamicBindings {
            wvp_vs_reg: 0,
            eye_vs_reg: 9,
            eye_ps_reg: 5,
            fog_vs_reg: 14,
            fog_col_ps_reg: 15,
            time_vs_reg: 20,
            ..Default::default()
        };
        let rot = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        let pos_scale = [3.0, 5.0, 7.0, 1.0];
        let mut vsf = [0u8; 4096];
        let mut psf = [0u8; 4096];
        psf[15 * 16 + 12..15 * 16 + 16].copy_from_slice(&1.0f32.to_le_bytes());
        let mut dirty = [false; 2];

        apply_dynamic_constants(
            &frame,
            &dyn_bind,
            &[1.0, 1.0, 1.0],
            &[1.0, 1.0, 1.0],
            DRAW_HAS_TRANSFORM,
            &rot,
            &pos_scale,
            4096,
            4096,
            &mut vsf,
            &mut psf,
            &mut dirty,
        );
        assert!(dirty[0] && dirty[1]);
        // WVP transposed has camera-relative translation (2, 3, 4) in column 3 of rows 0..2.
        assert_eq!(read_vec4(&vsf, 0), [1.0, 0.0, 0.0, 2.0]);
        assert_eq!(read_vec4(&vsf, 1), [0.0, 1.0, 0.0, 3.0]);
        assert_eq!(read_vec4(&vsf, 2), [0.0, 0.0, 1.0, 4.0]);
        assert_eq!(read_vec4(&vsf, 3), [0.0, 0.0, 0.0, 1.0]);
        // Eye in local space: (4-3, 6-5, 8-7) = (1, 1, 1), w = scale = 1.0.
        assert_eq!(read_vec4(&vsf, 9), [1.0, 1.0, 1.0, 1.0]);
        assert_eq!(read_vec4(&psf, 5), [1.0, 1.0, 1.0, 1.0]);
        assert_eq!(read_vec4(&vsf, 14), frame.fog_params);
        assert_eq!(read_vec4(&psf, 15), frame.fog_color);
        assert_eq!(read_vec4(&vsf, 20), frame.game_times);
    }
}
