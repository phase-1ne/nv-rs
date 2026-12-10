//! Capability-gated modern GPU submission tier for `NV_NATIVE_RENDERER=1`:
//! 64-bit sort-key draw bucketing, bindless texture slot heap with bindful fallback,
//! persistent multi-frame ring-buffer staging, shared VB/IB mega-buffer suballocator,
//! and GPU frustum + Hi-Z depth-pyramid occlusion culling for static opaque geometry.

use crate::fxhash::Map;
use d3d9_stream::Handle;
use std::sync::Arc;

/// Frames in flight carried by [`StagingRing`].
pub const FRAMES_IN_FLIGHT: usize = 3;

/// Initial per-frame byte budget for [`StagingRing`] (4 MiB).
const INITIAL_RING_SLICE_BYTES: usize = 4 * 1024 * 1024;

/// Uniform/storage dynamic-offset alignment required across Vulkan, D3D12, and Metal.
pub const STAGING_ALIGN: usize = 256;

/// Maximum bindless 2D texture slots allocated in one descriptor array.
pub const MAX_BINDLESS_TEXTURES: u32 = 4096;

/// Minimum adapter binding-array capacity needed before enabling bindless indexing.
const MIN_BINDLESS_ARRAY_ELEMENTS: u32 = 256;

/// Default shared vertex mega-buffer capacity (32 MiB).
pub const DEFAULT_MEGA_VB_BYTES: u64 = 32 * 1024 * 1024;

/// Default shared index mega-buffer capacity (16 MiB).
pub const DEFAULT_MEGA_IB_BYTES: u64 = 16 * 1024 * 1024;

/// Largest single allocation admitted into a mega-buffer (4 MiB); larger meshes stay standalone.
const MAX_MEGA_SUBALLOC_BYTES: u64 = 4 * 1024 * 1024;

/// Features optionally requested from the adapter for the native submission tier.
pub(crate) const WANTED_FEATURES: wgpu::Features = wgpu::Features::TEXTURE_BINDING_ARRAY
    .union(wgpu::Features::SAMPLED_TEXTURE_AND_STORAGE_BUFFER_ARRAY_NON_UNIFORM_INDEXING)
    .union(wgpu::Features::PARTIALLY_BOUND_BINDING_ARRAY)
    .union(wgpu::Features::MULTI_DRAW_INDIRECT_COUNT);

/// Returns true when `NV_NATIVE_RENDERER=1` (and `NV_PRESET` is not `vanilla`).
pub fn env_enabled() -> bool {
    if std::env::var("NV_PRESET")
        .ok()
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("vanilla"))
    {
        return false;
    }
    std::env::var("NV_NATIVE_RENDERER")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true"))
}

/// Optional environment overrides used by fallback tests and diagnostics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TierOverrides {
    pub force_bindful: bool,
    pub force_cpu_cull: bool,
    pub force_direct_draws: bool,
}

impl TierOverrides {
    pub fn from_env() -> Self {
        let flag = |name: &str| {
            std::env::var(name)
                .ok()
                .is_some_and(|v| matches!(v.trim(), "1" | "on" | "true"))
        };
        Self {
            force_bindful: flag("NV_NATIVE_RENDERER_FORCE_BINDFUL"),
            force_cpu_cull: flag("NV_NATIVE_RENDERER_FORCE_CPU_CULL"),
            force_direct_draws: flag("NV_NATIVE_RENDERER_FORCE_DIRECT"),
        }
    }
}

/// Negotiated native-renderer GPU capabilities for the active adapter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Capabilities {
    pub storage_regs: bool,
    pub bindless_textures: bool,
    pub bindless_capacity: u32,
    pub multi_draw_indirect: bool,
    pub multi_draw_indirect_count: bool,
    pub gpu_culling: bool,
}

impl Capabilities {
    /// Selects the highest safe feature tier supported by `(features, downlevel, limits)`.
    pub fn negotiate(
        features: wgpu::Features,
        downlevel: wgpu::DownlevelFlags,
        limits: &wgpu::Limits,
        storage_regs: bool,
        overrides: TierOverrides,
    ) -> Self {
        let bindless_feats = wgpu::Features::TEXTURE_BINDING_ARRAY
            | wgpu::Features::SAMPLED_TEXTURE_AND_STORAGE_BUFFER_ARRAY_NON_UNIFORM_INDEXING
            | wgpu::Features::PARTIALLY_BOUND_BINDING_ARRAY;
        let max_elements = limits.max_binding_array_elements_per_shader_stage;
        let bindless_textures = !overrides.force_bindful
            && features.contains(bindless_feats)
            && max_elements >= MIN_BINDLESS_ARRAY_ELEMENTS;
        let bindless_capacity = if bindless_textures {
            max_elements.min(MAX_BINDLESS_TEXTURES)
        } else {
            0
        };

        let indirect_ok = !overrides.force_direct_draws
            && downlevel.contains(wgpu::DownlevelFlags::INDIRECT_EXECUTION);
        let multi_draw_indirect_count =
            indirect_ok && features.contains(wgpu::Features::MULTI_DRAW_INDIRECT_COUNT);

        let compute_ok = downlevel.contains(wgpu::DownlevelFlags::COMPUTE_SHADERS)
            && limits.max_storage_buffers_per_shader_stage >= 3;
        let gpu_culling = !overrides.force_cpu_cull && indirect_ok && compute_ok;

        Self {
            storage_regs,
            bindless_textures,
            bindless_capacity,
            multi_draw_indirect: indirect_ok,
            multi_draw_indirect_count,
            gpu_culling,
        }
    }
}

/// Pass ordering bucket occupying bits `63..=60` of a 64-bit [`SortKey`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum SortBucket {
    Shadow = 0,
    WorldOpaque = 1,
    Decal = 2,
    Water = 3,
    WorldAlpha = 4,
    FirstPerson = 5,
    ImageSpace = 6,
    Ui = 7,
}

/// 64-bit draw sort key minimizing PSO, descriptor, and mesh churn while preserving
/// back-to-front alpha order and exact original submission order on key ties.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SortKey(pub u64);

impl SortKey {
    /// Builds an opaque draw key: bucket -> pipeline -> material -> mesh -> front-to-back depth.
    #[inline]
    pub const fn opaque(
        bucket: SortBucket,
        pipeline_id: u16,
        material_id: u16,
        mesh_id: u16,
        depth_front_to_back: u16,
    ) -> Self {
        let bits = ((bucket as u64 & 0xf) << 60)
            | ((pipeline_id as u64) << 44)
            | ((material_id as u64) << 28)
            | (((mesh_id as u64) & 0xfff) << 16)
            | (depth_front_to_back as u64);
        Self(bits)
    }

    /// Builds an alpha draw key: bucket -> back-to-front depth (24-bit) -> original draw order.
    #[inline]
    pub const fn alpha(bucket: SortBucket, depth_back_to_front: u32, order: u32) -> Self {
        let inv_depth = 0x00ff_ffffu32.saturating_sub(depth_back_to_front & 0x00ff_ffff);
        let bits = ((bucket as u64 & 0xf) << 60)
            | ((inv_depth as u64) << 36)
            | (order as u64 & 0x000f_ffff_ffff);
        Self(bits)
    }

    /// Builds a strictly sequential draw key (UI, decals, image-space).
    #[inline]
    pub const fn sequential(bucket: SortBucket, order: u32) -> Self {
        let bits = ((bucket as u64 & 0xf) << 60) | (order as u64);
        Self(bits)
    }

    /// Quantizes normalized camera-space depth in `[0.0, 1.0]` to 16-bit unsigned integer.
    #[inline]
    pub fn quantize_depth_u16(depth01: f32) -> u16 {
        let clamped = if depth01.is_nan() {
            1.0
        } else {
            depth01.clamp(0.0, 1.0)
        };
        (clamped * f32::from(u16::MAX)) as u16
    }

    /// Quantizes normalized camera-space depth in `[0.0, 1.0]` to 24-bit unsigned integer.
    #[inline]
    pub fn quantize_depth_u24(depth01: f32) -> u32 {
        let clamped = if depth01.is_nan() {
            1.0
        } else {
            depth01.clamp(0.0, 1.0)
        };
        (clamped * 16_777_215.0) as u32
    }
}

/// Stable sort of draw indices by `(SortKey, original_index)` so depth ties stay deterministic.
pub fn sort_draw_indices(keys: &[SortKey], out_order: &mut Vec<u32>) {
    out_order.clear();
    out_order.extend(0..keys.len() as u32);
    out_order.sort_unstable_by(|&a, &b| {
        keys[a as usize]
            .cmp(&keys[b as usize])
            .then_with(|| a.cmp(&b))
    });
}

/// Stable 2D texture slot table for bindless descriptor indexing with clean bindful fallback.
pub struct BindlessHeap {
    capacity: u32,
    by_handle: Map<Handle, u32>,
    slots: Vec<Option<Handle>>,
    free: Vec<u32>,
    dirty: bool,
    generation: u64,
}

impl BindlessHeap {
    pub fn new(capacity: u32) -> Self {
        Self {
            capacity,
            by_handle: Map::default(),
            slots: Vec::new(),
            free: Vec::new(),
            dirty: true,
            generation: 0,
        }
    }

    #[inline]
    pub fn enabled(&self) -> bool {
        self.capacity > 0
    }

    #[inline]
    pub fn capacity(&self) -> u32 {
        self.capacity
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.by_handle.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.by_handle.is_empty()
    }

    #[inline]
    pub fn slot_of(&self, handle: Handle) -> Option<u32> {
        self.by_handle.get(&handle).copied()
    }

    #[inline]
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    #[inline]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Registers `handle` into a stable slot, returning `None` when bindless is disabled or full.
    pub fn register(&mut self, handle: Handle) -> Option<u32> {
        if self.capacity == 0 || handle == 0 {
            return None;
        }
        if let Some(&slot) = self.by_handle.get(&handle) {
            return Some(slot);
        }
        let slot = if let Some(slot) = self.free.pop() {
            self.slots[slot as usize] = Some(handle);
            slot
        } else {
            let slot = self.slots.len() as u32;
            if slot >= self.capacity {
                return None;
            }
            self.slots.push(Some(handle));
            slot
        };
        self.by_handle.insert(handle, slot);
        self.dirty = true;
        self.generation += 1;
        Some(slot)
    }

    /// Frees `handle`'s slot when its D3D9 texture is destroyed.
    pub fn unregister(&mut self, handle: Handle) -> bool {
        let Some(slot) = self.by_handle.remove(&handle) else {
            return false;
        };
        self.slots[slot as usize] = None;
        self.free.push(slot);
        self.dirty = true;
        self.generation += 1;
        true
    }

    pub fn clear(&mut self) {
        self.by_handle.clear();
        self.slots.clear();
        self.free.clear();
        self.dirty = true;
        self.generation += 1;
    }

    /// Marks the GPU descriptor array rebuilt at the current generation.
    pub fn mark_clean(&mut self) {
        self.dirty = false;
    }
}

/// Persistent multi-frame CPU-to-GPU ring buffer for compact per-instance uniform/skinning data.
pub struct StagingRing {
    slice_size: usize,
    frame_idx: usize,
    cursor: usize,
    cpu_scratch: Vec<u8>,
    gpu_buffer: Option<Arc<wgpu::Buffer>>,
}

impl StagingRing {
    pub fn new(device: Option<&wgpu::Device>, slice_size: usize) -> Self {
        let slice_size = align_up(slice_size.max(STAGING_ALIGN), STAGING_ALIGN);
        let gpu_buffer = device.map(|dev| Arc::new(Self::make_buffer(dev, slice_size)));
        Self {
            slice_size,
            frame_idx: 0,
            cursor: 0,
            cpu_scratch: Vec::with_capacity(slice_size.min(256 * 1024)),
            gpu_buffer,
        }
    }

    fn make_buffer(device: &wgpu::Device, slice_size: usize) -> wgpu::Buffer {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("native-staging-ring"),
            size: (slice_size * FRAMES_IN_FLIGHT) as u64,
            usage: wgpu::BufferUsages::COPY_SRC
                | wgpu::BufferUsages::COPY_DST
                | wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::UNIFORM,
            mapped_at_creation: false,
        })
    }

    /// Advances to the next in-flight frame slice and resets the write cursor.
    pub fn begin_frame(&mut self) {
        self.frame_idx = (self.frame_idx + 1) % FRAMES_IN_FLIGHT;
        self.cursor = 0;
        self.cpu_scratch.clear();
    }

    /// Suballocates `bytes.len()` bytes aligned to [`STAGING_ALIGN`], returning the byte offset
    /// within the GPU ring buffer.
    pub fn push_aligned(&mut self, bytes: &[u8]) -> u64 {
        let aligned_len = align_up(bytes.len().max(1), STAGING_ALIGN);
        let local_offset = self.cursor;
        let end = local_offset + aligned_len;
        if end > self.slice_size {
            self.slice_size = align_up(end.next_power_of_two(), STAGING_ALIGN);
            self.gpu_buffer = None;
        }
        self.cpu_scratch.resize(end, 0);
        self.cpu_scratch[local_offset..local_offset + bytes.len()].copy_from_slice(bytes);
        self.cursor = end;
        (self.frame_idx * self.slice_size + local_offset) as u64
    }

    /// Uploads the active frame slice to the GPU ring buffer in a single `write_buffer` call.
    pub fn flush(&mut self, device: &wgpu::Device, queue: &wgpu::Queue) -> Arc<wgpu::Buffer> {
        let buf = self
            .gpu_buffer
            .get_or_insert_with(|| Arc::new(Self::make_buffer(device, self.slice_size)))
            .clone();
        if !self.cpu_scratch.is_empty() {
            let base = (self.frame_idx * self.slice_size) as u64;
            queue.write_buffer(&buf, base, &self.cpu_scratch);
        }
        buf
    }

    #[inline]
    pub fn used_bytes(&self) -> usize {
        self.cursor
    }

    #[inline]
    pub fn slice_size(&self) -> usize {
        self.slice_size
    }
}

/// Byte suballocation returned by [`MegaBuffer`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MegaAlloc {
    pub offset: u64,
    pub size: u64,
}

/// Coalescing free-list suballocator for shared vertex/index mega-buffers enabling
/// `multi_draw_indexed_indirect` batches without per-mesh buffer binds.
pub struct MegaBuffer {
    capacity: u64,
    align: u64,
    free: Vec<MegaAlloc>,
    allocated_bytes: u64,
    gpu_buffer: Option<Arc<wgpu::Buffer>>,
}

impl MegaBuffer {
    pub fn new(capacity: u64, align: u64) -> Self {
        let align = align.max(4);
        let capacity = align_up_u64(capacity.max(align), align);
        Self {
            capacity,
            align,
            free: vec![MegaAlloc {
                offset: 0,
                size: capacity,
            }],
            allocated_bytes: 0,
            gpu_buffer: None,
        }
    }

    pub fn ensure_gpu(
        &mut self,
        device: &wgpu::Device,
        label: &'static str,
        usage: wgpu::BufferUsages,
    ) -> Arc<wgpu::Buffer> {
        self.gpu_buffer
            .get_or_insert_with(|| {
                Arc::new(device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some(label),
                    size: self.capacity,
                    usage: usage | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                }))
            })
            .clone()
    }

    /// Allocates an aligned range of `size` bytes, or `None` if oversized or full.
    pub fn alloc(&mut self, size: u64) -> Option<MegaAlloc> {
        if size == 0 || size > MAX_MEGA_SUBALLOC_BYTES {
            return None;
        }
        let want = align_up_u64(size, self.align);
        let idx = self.free.iter().position(|r| r.size >= want)?;
        let range = self.free[idx];
        let out = MegaAlloc {
            offset: range.offset,
            size: want,
        };
        if range.size == want {
            self.free.remove(idx);
        } else {
            self.free[idx] = MegaAlloc {
                offset: range.offset + want,
                size: range.size - want,
            };
        }
        self.allocated_bytes += want;
        Some(out)
    }

    /// Returns a range to the free list and coalesces adjacent free blocks.
    pub fn free(&mut self, alloc: MegaAlloc) {
        if alloc.size == 0 {
            return;
        }
        self.allocated_bytes = self.allocated_bytes.saturating_sub(alloc.size);
        let pos = self.free.partition_point(|r| r.offset < alloc.offset);
        self.free.insert(pos, alloc);
        if pos + 1 < self.free.len()
            && self.free[pos].offset + self.free[pos].size == self.free[pos + 1].offset
        {
            let next_size = self.free.remove(pos + 1).size;
            self.free[pos].size += next_size;
        }
        if pos > 0 && self.free[pos - 1].offset + self.free[pos - 1].size == self.free[pos].offset {
            let cur_size = self.free.remove(pos).size;
            self.free[pos - 1].size += cur_size;
        }
    }

    pub fn clear(&mut self) {
        self.free.clear();
        self.free.push(MegaAlloc {
            offset: 0,
            size: self.capacity,
        });
        self.allocated_bytes = 0;
    }

    #[inline]
    pub fn allocated_bytes(&self) -> u64 {
        self.allocated_bytes
    }

    #[inline]
    pub fn free_segments(&self) -> usize {
        self.free.len()
    }
}

/// One static opaque instance submitted to [`GpuCuller`] or [`cull_cpu`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[repr(C)]
pub struct CullInstance {
    /// World-space bounding sphere: `[cx, cy, cz, radius]`.
    pub sphere: [f32; 4],
    pub index_count: u32,
    pub first_index: u32,
    pub base_vertex: i32,
    pub first_instance: u32,
}

/// Output record matching `wgpu::util::DrawIndexedIndirectArgs` (20 bytes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct DrawIndexedIndirect {
    pub index_count: u32,
    pub instance_count: u32,
    pub first_index: u32,
    pub base_vertex: i32,
    pub first_instance: u32,
}

/// Uniform parameters consumed by [`CULL_WGSL`] and [`cull_cpu`].
#[derive(Clone, Copy, Debug, Default)]
#[repr(C)]
pub struct CullUniforms {
    /// Six inward-facing frustum planes `(nx, ny, nz, d)` where `dot(n, p) + d >= -r` is visible.
    pub planes: [[f32; 4]; 6],
    /// Column-major `view * projection` matrix used for Hi-Z screen-space projection.
    pub view_proj: [[f32; 4]; 4],
    /// `[hiz_width, hiz_height, hiz_mips, instance_count]`.
    pub params: [u32; 4],
    /// `[use_hiz (0/1), pad, pad, pad]`.
    pub flags: [u32; 4],
}

/// Compute shader building one max-Z mip level of the Hi-Z occlusion pyramid.
pub const HIZ_WGSL: &str = r#"
@group(0) @binding(0) var src_depth: texture_2d<f32>;
@group(0) @binding(1) var dst_depth: texture_storage_2d<r32float, write>;

@compute @workgroup_size(8, 8, 1)
fn build_hiz(@builtin(global_invocation_id) gid: vec3<u32>) {
    let dst_dim = textureDimensions(dst_depth);
    if (gid.x >= dst_dim.x || gid.y >= dst_dim.y) {
        return;
    }
    let src_dim = textureDimensions(src_depth);
    let base = gid.xy * vec2<u32>(2u, 2u);
    let p00 = min(base, src_dim - vec2<u32>(1u, 1u));
    let p10 = min(base + vec2<u32>(1u, 0u), src_dim - vec2<u32>(1u, 1u));
    let p01 = min(base + vec2<u32>(0u, 1u), src_dim - vec2<u32>(1u, 1u));
    let p11 = min(base + vec2<u32>(1u, 1u), src_dim - vec2<u32>(1u, 1u));
    let d00 = textureLoad(src_depth, vec2<i32>(p00), 0).x;
    let d10 = textureLoad(src_depth, vec2<i32>(p10), 0).x;
    let d01 = textureLoad(src_depth, vec2<i32>(p01), 0).x;
    let d11 = textureLoad(src_depth, vec2<i32>(p11), 0).x;
    let max_z = max(max(d00, d10), max(d01, d11));
    textureStore(dst_depth, vec2<i32>(gid.xy), vec4<f32>(max_z, 0.0, 0.0, 1.0));
}
"#;

/// Compute shader performing 6-plane frustum culling and optional Hi-Z occlusion culling,
/// writing `DrawIndexedIndirectArgs` entries directly for `multi_draw_indexed_indirect`.
pub const CULL_WGSL: &str = r#"
struct CullUniforms {
    planes: array<vec4<f32>, 6>,
    view_proj: mat4x4<f32>,
    params: vec4<u32>,
    flags: vec4<u32>,
};

struct CullInstance {
    sphere: vec4<f32>,
    index_count: u32,
    first_index: u32,
    base_vertex: i32,
    first_instance: u32,
};

struct IndirectArgs {
    index_count: u32,
    instance_count: u32,
    first_index: u32,
    base_vertex: i32,
    first_instance: u32,
};

@group(0) @binding(0) var<uniform> u: CullUniforms;
@group(0) @binding(1) var<storage, read> instances: array<CullInstance>;
@group(0) @binding(2) var<storage, read_write> out_args: array<IndirectArgs>;
@group(0) @binding(3) var hiz_tex: texture_2d<f32>;

@compute @workgroup_size(64, 1, 1)
fn cull_main(@builtin(global_invocation_id) gid: vec3<u32>) {
    let idx = gid.x;
    if (idx >= u.params.w) {
        return;
    }
    let inst = instances[idx];
    let center = inst.sphere.xyz;
    let radius = inst.sphere.w;
    var visible = true;
    for (var i = 0u; i < 6u; i = i + 1u) {
        let p = u.planes[i];
        if (dot(p.xyz, center) + p.w < -radius) {
            visible = false;
            break;
        }
    }
    if (visible && u.flags.x != 0u && u.params.x > 0u && u.params.y > 0u) {
        let clip = u.view_proj * vec4<f32>(center, 1.0);
        if (clip.w > radius && clip.w > 0.001) {
            let ndc_x = clip.x / clip.w;
            let ndc_y = clip.y / clip.w;
            let uv = vec2<f32>(ndc_x * 0.5 + 0.5, 0.5 - ndc_y * 0.5);
            if (uv.x >= 0.0 && uv.x <= 1.0 && uv.y >= 0.0 && uv.y <= 1.0) {
                let near_z = max(0.0, (clip.z - radius) / clip.w);
                let dim = vec2<f32>(f32(u.params.x), f32(u.params.y));
                let px_radius = max(1.0, (radius / clip.w) * max(dim.x, dim.y) * 0.5);
                let max_mip = i32(max(u.params.z, 1u) - 1u);
                let mip = clamp(i32(ceil(log2(px_radius))), 0, max_mip);
                let mip_dim = max(vec2<u32>(1u, 1u), textureDimensions(hiz_tex, mip));
                let texel = clamp(
                    vec2<i32>(uv * vec2<f32>(f32(mip_dim.x), f32(mip_dim.y))),
                    vec2<i32>(0, 0),
                    vec2<i32>(mip_dim) - vec2<i32>(1, 1)
                );
                let hiz_z = textureLoad(hiz_tex, texel, mip).x;
                if (near_z > hiz_z) {
                    visible = false;
                }
            }
        }
    }
    out_args[idx] = IndirectArgs(
        inst.index_count,
        select(0u, 1u, visible),
        inst.first_index,
        inst.base_vertex,
        inst.first_instance
    );
}
"#;

/// Exact CPU frustum culling fallback matching [`CULL_WGSL`]'s 6-plane test.
pub fn cull_cpu(
    uniforms: &CullUniforms,
    instances: &[CullInstance],
    out: &mut Vec<DrawIndexedIndirect>,
) {
    out.clear();
    out.reserve(instances.len());
    for inst in instances {
        let [cx, cy, cz, r] = inst.sphere;
        let mut visible = true;
        for &[nx, ny, nz, d] in &uniforms.planes {
            if nx * cx + ny * cy + nz * cz + d < -r {
                visible = false;
                break;
            }
        }
        out.push(DrawIndexedIndirect {
            index_count: inst.index_count,
            instance_count: u32::from(visible),
            first_index: inst.first_index,
            base_vertex: inst.base_vertex,
            first_instance: inst.first_instance,
        });
    }
}

/// Precompiled GPU frustum + Hi-Z occlusion culling pipelines (created only when supported).
pub struct GpuCuller {
    _hiz_pipeline: wgpu::ComputePipeline,
    _cull_pipeline: wgpu::ComputePipeline,
}

impl GpuCuller {
    pub fn new(device: &wgpu::Device) -> Self {
        let hiz_mod = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("native-hiz-wgsl"),
            source: wgpu::ShaderSource::Wgsl(HIZ_WGSL.into()),
        });
        let hiz_pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("native-hiz-pipeline"),
            layout: None,
            module: &hiz_mod,
            entry_point: Some("build_hiz"),
            compilation_options: Default::default(),
            cache: None,
        });

        let cull_mod = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("native-cull-wgsl"),
            source: wgpu::ShaderSource::Wgsl(CULL_WGSL.into()),
        });
        let cull_pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("native-cull-pipeline"),
            layout: None,
            module: &cull_mod,
            entry_point: Some("cull_main"),
            compilation_options: Default::default(),
            cache: None,
        });

        Self {
            _hiz_pipeline: hiz_pipeline,
            _cull_pipeline: cull_pipeline,
        }
    }
}

/// Top-level holder attached to `Device` when `NV_NATIVE_RENDERER=1`.
pub struct NativeTier {
    pub caps: Capabilities,
    pub bindless: BindlessHeap,
    pub staging: StagingRing,
    pub mega_vb: MegaBuffer,
    pub mega_ib: MegaBuffer,
    pub culler: Option<GpuCuller>,
}

impl NativeTier {
    pub fn new(device: &wgpu::Device, caps: Capabilities) -> Self {
        let bindless = BindlessHeap::new(caps.bindless_capacity);
        let staging = StagingRing::new(Some(device), INITIAL_RING_SLICE_BYTES);
        let mega_vb = MegaBuffer::new(DEFAULT_MEGA_VB_BYTES, 16);
        let mega_ib = MegaBuffer::new(DEFAULT_MEGA_IB_BYTES, 4);
        let culler = caps.gpu_culling.then(|| GpuCuller::new(device));
        Self {
            caps,
            bindless,
            staging,
            mega_vb,
            mega_ib,
            culler,
        }
    }

    pub fn begin_frame(&mut self) {
        self.staging.begin_frame();
    }

    pub fn reset(&mut self) {
        self.bindless.clear();
        self.staging.begin_frame();
        self.mega_vb.clear();
        self.mega_ib.clear();
    }
}

#[inline]
const fn align_up(v: usize, align: usize) -> usize {
    (v + align - 1) & !(align - 1)
}

#[inline]
const fn align_up_u64(v: u64, align: u64) -> u64 {
    (v + align - 1) & !(align - 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_negotiation_handles_vulkan_metal_and_fallback_tiers() {
        let limits = wgpu::Limits {
            max_binding_array_elements_per_shader_stage: 500_000,
            max_storage_buffers_per_shader_stage: 8,
            ..Default::default()
        };

        // Vulkan / DX12 full tier.
        let vk = Capabilities::negotiate(
            WANTED_FEATURES,
            wgpu::DownlevelFlags::INDIRECT_EXECUTION | wgpu::DownlevelFlags::COMPUTE_SHADERS,
            &limits,
            true,
            TierOverrides::default(),
        );
        assert!(vk.bindless_textures);
        assert_eq!(vk.bindless_capacity, MAX_BINDLESS_TEXTURES);
        assert!(vk.multi_draw_indirect);
        assert!(vk.multi_draw_indirect_count);
        assert!(vk.gpu_culling);

        // Metal tier: bindless + indirect + GPU culling, without MULTI_DRAW_INDIRECT_COUNT.
        let metal_feats = WANTED_FEATURES - wgpu::Features::MULTI_DRAW_INDIRECT_COUNT;
        let metal = Capabilities::negotiate(
            metal_feats,
            wgpu::DownlevelFlags::INDIRECT_EXECUTION | wgpu::DownlevelFlags::COMPUTE_SHADERS,
            &limits,
            true,
            TierOverrides::default(),
        );
        assert!(metal.bindless_textures);
        assert!(metal.multi_draw_indirect);
        assert!(!metal.multi_draw_indirect_count);
        assert!(metal.gpu_culling);

        // Forced bindful + CPU cull fallback tier (also models downlevel/software adapters).
        let fallback = Capabilities::negotiate(
            WANTED_FEATURES,
            wgpu::DownlevelFlags::INDIRECT_EXECUTION | wgpu::DownlevelFlags::COMPUTE_SHADERS,
            &limits,
            true,
            TierOverrides {
                force_bindful: true,
                force_cpu_cull: true,
                force_direct_draws: true,
            },
        );
        assert!(!fallback.bindless_textures);
        assert_eq!(fallback.bindless_capacity, 0);
        assert!(!fallback.multi_draw_indirect);
        assert!(!fallback.gpu_culling);

        // Downlevel adapter without binding arrays or compute.
        let low = Capabilities::negotiate(
            wgpu::Features::empty(),
            wgpu::DownlevelFlags::empty(),
            &wgpu::Limits::downlevel_defaults(),
            false,
            TierOverrides::default(),
        );
        assert!(!low.bindless_textures);
        assert!(!low.multi_draw_indirect);
        assert!(!low.gpu_culling);
    }

    #[test]
    fn sort_key_buckets_opaque_alpha_ui_and_breaks_ties_deterministically() {
        let keys = [
            SortKey::sequential(SortBucket::Ui, 0),
            SortKey::alpha(SortBucket::WorldAlpha, SortKey::quantize_depth_u24(0.2), 1),
            SortKey::alpha(SortBucket::WorldAlpha, SortKey::quantize_depth_u24(0.8), 2),
            SortKey::opaque(SortBucket::WorldOpaque, 2, 10, 5, 400),
            SortKey::opaque(SortBucket::WorldOpaque, 1, 10, 5, 500),
            SortKey::opaque(SortBucket::WorldOpaque, 1, 10, 5, 500),
            SortKey::opaque(SortBucket::WorldOpaque, 1, 10, 5, 100),
        ];
        let mut order = Vec::new();
        sort_draw_indices(&keys, &mut order);
        // Opaque (pipe 1 near, pipe 1 far [4 before 5], pipe 2), then alpha far-to-near (2 then 1), then UI (0).
        assert_eq!(order, vec![6, 4, 5, 3, 2, 1, 0]);
    }

    #[test]
    fn bindless_heap_allocates_reuses_and_respects_capacity() {
        let mut heap = BindlessHeap::new(2);
        assert!(heap.enabled());
        assert_eq!(heap.register(0x100), Some(0));
        assert_eq!(heap.register(0x100), Some(0));
        assert_eq!(heap.register(0x200), Some(1));
        assert_eq!(heap.register(0x300), None);
        assert!(heap.unregister(0x100));
        assert_eq!(heap.register(0x300), Some(0));
        assert_eq!(heap.slot_of(0x300), Some(0));
        assert_eq!(heap.len(), 2);

        let mut disabled = BindlessHeap::new(0);
        assert!(!disabled.enabled());
        assert_eq!(disabled.register(0x100), None);
    }

    #[test]
    fn mega_buffer_suballocates_and_coalesces_adjacent_frees() {
        let mut mega = MegaBuffer::new(1024, 16);
        let a = mega.alloc(100).unwrap();
        let b = mega.alloc(200).unwrap();
        let c = mega.alloc(100).unwrap();
        assert_eq!(a.offset, 0);
        assert_eq!(a.size, 112);
        assert_eq!(b.offset, 112);
        assert_eq!(c.offset, 320);

        mega.free(b);
        assert_eq!(mega.free_segments(), 2);
        mega.free(a);
        assert_eq!(mega.free_segments(), 2);
        mega.free(c);
        assert_eq!(mega.free_segments(), 1);
        assert_eq!(mega.allocated_bytes(), 0);
        assert!(mega.alloc(MAX_MEGA_SUBALLOC_BYTES + 1).is_none());
    }

    #[test]
    fn staging_ring_aligns_and_rotates_three_frames() {
        let mut ring = StagingRing::new(None, 1024);
        let off0 = ring.push_aligned(&[1u8; 40]);
        let off1 = ring.push_aligned(&[2u8; 12]);
        assert_eq!(off0, 0);
        assert_eq!(off1, STAGING_ALIGN as u64);
        assert_eq!(ring.used_bytes(), 2 * STAGING_ALIGN);

        ring.begin_frame();
        let off_f1 = ring.push_aligned(&[3u8; 16]);
        assert_eq!(off_f1, ring.slice_size() as u64);

        ring.begin_frame();
        let off_f2 = ring.push_aligned(&[4u8; 16]);
        assert_eq!(off_f2, (2 * ring.slice_size()) as u64);

        ring.begin_frame();
        let off_f3 = ring.push_aligned(&[5u8; 16]);
        assert_eq!(off_f3, 0);
    }

    #[test]
    fn hiz_and_cull_wgsl_validate_with_naga() {
        for (name, src) in [("HIZ_WGSL", HIZ_WGSL), ("CULL_WGSL", CULL_WGSL)] {
            let module =
                naga::front::wgsl::parse_str(src).unwrap_or_else(|e| panic!("{name} parse: {e}"));
            let mut validator = naga::valid::Validator::new(
                naga::valid::ValidationFlags::all(),
                naga::valid::Capabilities::all(),
            );
            validator
                .validate(&module)
                .unwrap_or_else(|e| panic!("{name} validate: {e}"));
        }
    }

    #[test]
    fn cpu_frustum_culling_accepts_inside_and_rejects_outside_spheres() {
        // Axis-aligned box frustum [-10, 10]^3.
        let uniforms = CullUniforms {
            planes: [
                [1.0, 0.0, 0.0, 10.0],
                [-1.0, 0.0, 0.0, 10.0],
                [0.0, 1.0, 0.0, 10.0],
                [0.0, -1.0, 0.0, 10.0],
                [0.0, 0.0, 1.0, 10.0],
                [0.0, 0.0, -1.0, 10.0],
            ],
            ..Default::default()
        };
        let instances = [
            CullInstance {
                sphere: [0.0, 0.0, 0.0, 1.0],
                index_count: 36,
                first_index: 0,
                base_vertex: 0,
                first_instance: 0,
            },
            CullInstance {
                sphere: [10.5, 0.0, 0.0, 1.0], // intersects +x=10 plane -> visible
                index_count: 24,
                first_index: 36,
                base_vertex: 8,
                first_instance: 1,
            },
            CullInstance {
                sphere: [15.0, 0.0, 0.0, 1.0], // strictly outside -> culled
                index_count: 12,
                first_index: 60,
                base_vertex: 16,
                first_instance: 2,
            },
        ];
        let mut out = Vec::new();
        cull_cpu(&uniforms, &instances, &mut out);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].instance_count, 1);
        assert_eq!(out[1].instance_count, 1);
        assert_eq!(out[2].instance_count, 0);
        assert_eq!(out[1].base_vertex, 8);
    }
}
