//! Declarative per-frame render graph modeling Fallout: New Vegas's render passes, explicit
//! barrier/self-sampling copy edges (such as `ISWATERDISPLACEMENTTEXOFFSET`), occlusion queries,
//! CPU read-backs, and greedy transient render-target aliasing.

use std::collections::VecDeque;
use std::sync::Arc;

/// Handle to a logical render-graph resource (transient or imported external surface).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ResourceId(pub u32);

/// Handle to a logical render-graph pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PassId(pub u32);

/// Physical aliased texture slot assigned by the graph compiler for transient targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PhysicalSlot(pub usize);

/// Logical pass categories matching the game's frame structure.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PassKind {
    ShadowMap,
    WorldOpaque,
    DepthPyramid,
    WaterReflection,
    WorldAlpha,
    FirstPerson,
    ImageSpace,
    SelfSampleCopy,
    SunOcclusionQuery,
    Ui,
    CpuReadback,
    Present,
}

/// Resource specification used for lifetime tracking and transient target aliasing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TargetSpec {
    pub width: u32,
    pub height: u32,
    pub levels: u32,
    pub format: wgpu::TextureFormat,
    pub samples: u32,
    pub cube: bool,
    pub usage: wgpu::TextureUsages,
}

impl TargetSpec {
    /// Two transient resources may alias the same physical GPU texture when their format,
    /// dimensions, mip count, sample count, layer shape, and required usages are compatible.
    pub fn compatible_with(&self, other: &Self) -> bool {
        self.width == other.width
            && self.height == other.height
            && self.levels == other.levels
            && self.format == other.format
            && self.samples == other.samples
            && self.cube == other.cube
    }
}

#[derive(Clone, Debug)]
struct ResourceNode {
    name: &'static str,
    spec: TargetSpec,
    imported: bool,
}

/// How a pass accesses a resource.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    ReadSampled,
    WriteColor,
    WriteDepth,
    ReadDepth,
    CopySrc,
    CopyDst,
    /// Pass both renders into this color target and samples its prior contents (for example
    /// image-space passes such as `ISWATERDISPLACEMENTTEXOFFSET`). The graph compiler inserts an
    /// explicit `SelfSampleCopy` edge into a transient scratch target before the pass.
    SelfSampledColor,
}

impl Access {
    fn is_write(self) -> bool {
        matches!(
            self,
            Self::WriteColor | Self::WriteDepth | Self::CopyDst | Self::SelfSampledColor
        )
    }
}

#[derive(Clone, Debug)]
pub struct PassAccess {
    pub resource: ResourceId,
    pub access: Access,
}

#[derive(Clone, Debug)]
struct PassNode {
    name: &'static str,
    kind: PassKind,
    accesses: Vec<PassAccess>,
    explicit_deps: Vec<PassId>,
}

/// Explicit copy edge inserted before a self-sampling pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CopyEdge {
    pub before_pass: PassId,
    pub src: ResourceId,
    pub scratch: ResourceId,
}

/// Graph compilation failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GraphError {
    CycleDetected,
    InvalidResource(ResourceId),
    InvalidPass(PassId),
}

/// Builder for one frame's declarative render graph.
#[derive(Default)]
pub struct GraphBuilder {
    resources: Vec<ResourceNode>,
    passes: Vec<PassNode>,
}

impl GraphBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn import_resource(&mut self, name: &'static str, spec: TargetSpec) -> ResourceId {
        let id = ResourceId(self.resources.len() as u32);
        self.resources.push(ResourceNode {
            name,
            spec,
            imported: true,
        });
        id
    }

    pub fn create_transient(&mut self, name: &'static str, spec: TargetSpec) -> ResourceId {
        let id = ResourceId(self.resources.len() as u32);
        self.resources.push(ResourceNode {
            name,
            spec,
            imported: false,
        });
        id
    }

    pub fn add_pass(
        &mut self,
        name: &'static str,
        kind: PassKind,
        accesses: Vec<PassAccess>,
        explicit_deps: Vec<PassId>,
    ) -> PassId {
        let id = PassId(self.passes.len() as u32);
        self.passes.push(PassNode {
            name,
            kind,
            accesses,
            explicit_deps,
        });
        id
    }

    /// Validates, expands `SelfSampledColor` into explicit `SelfSampleCopy` passes, computes a
    /// stable topological execution order, and assigns aliased physical slots to transient targets.
    pub fn compile(mut self) -> Result<CompiledGraph, GraphError> {
        let orig_pass_count = self.passes.len();
        for p in &self.passes {
            for a in &p.accesses {
                if a.resource.0 as usize >= self.resources.len() {
                    return Err(GraphError::InvalidResource(a.resource));
                }
            }
            for &dep in &p.explicit_deps {
                if dep.0 as usize >= orig_pass_count {
                    return Err(GraphError::InvalidPass(dep));
                }
            }
        }

        // Expand SelfSampledColor accesses into explicit pre-pass SelfSampleCopy nodes.
        let mut copy_edges = Vec::new();
        for pidx in 0..orig_pass_count {
            let mut self_sampled = Vec::new();
            for (aidx, acc) in self.passes[pidx].accesses.iter().enumerate() {
                if acc.access == Access::SelfSampledColor {
                    self_sampled.push((aidx, acc.resource));
                }
            }
            for (aidx, src) in self_sampled {
                let mut scratch_spec = self.resources[src.0 as usize].spec;
                scratch_spec.usage |=
                    wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING;
                let scratch = self.create_transient("self_sample_scratch", scratch_spec);
                let copy_id = PassId(self.passes.len() as u32);
                self.passes.push(PassNode {
                    name: "self_sample_copy",
                    kind: PassKind::SelfSampleCopy,
                    accesses: vec![
                        PassAccess {
                            resource: src,
                            access: Access::CopySrc,
                        },
                        PassAccess {
                            resource: scratch,
                            access: Access::CopyDst,
                        },
                    ],
                    explicit_deps: Vec::new(),
                });
                // Original pass writes `src`, samples `scratch`, and depends on `copy_id`.
                self.passes[pidx].accesses[aidx].access = Access::WriteColor;
                self.passes[pidx].accesses.push(PassAccess {
                    resource: scratch,
                    access: Access::ReadSampled,
                });
                self.passes[pidx].explicit_deps.push(copy_id);
                copy_edges.push(CopyEdge {
                    before_pass: PassId(pidx as u32),
                    src,
                    scratch,
                });
            }
        }

        let n = self.passes.len();
        let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
        let mut indeg: Vec<usize> = vec![0; n];

        let mut add_edge = |from: usize, to: usize| {
            if from != to && !adj[from].contains(&to) {
                adj[from].push(to);
                indeg[to] += 1;
            }
        };

        // Explicit pass dependencies.
        for (to, p) in self.passes.iter().enumerate() {
            for &dep in &p.explicit_deps {
                add_edge(dep.0 as usize, to);
            }
        }

        // Data-hazard dependencies (RAW, WAR, WAW) derived in declaration order.
        // Note: synthetic SelfSampleCopy passes appended at the end are ordered before their
        // consumer via explicit_deps, and after the last writer of `src` prior to that consumer.
        let mut last_writer: Vec<Option<usize>> = vec![None; self.resources.len()];
        let mut last_readers: Vec<Vec<usize>> = vec![Vec::new(); self.resources.len()];

        // Build copy-consumer lookup so synthetic copies inherit the producer chain of `src`.
        let mut copy_for_pass: Vec<Vec<(usize, ResourceId)>> = vec![Vec::new(); orig_pass_count];
        for ce in &copy_edges {
            // Find the copy pass that writes `ce.scratch`.
            if let Some(copy_idx) = self.passes.iter().rposition(|p| {
                p.kind == PassKind::SelfSampleCopy
                    && p.accesses.iter().any(|a| a.resource == ce.scratch)
            }) {
                copy_for_pass[ce.before_pass.0 as usize].push((copy_idx, ce.src));
            }
        }

        for (pidx, copies) in copy_for_pass.iter().enumerate().take(orig_pass_count) {
            // Schedule synthetic self-sample copies right before `pidx`.
            for &(copy_idx, src) in copies {
                if let Some(w) = last_writer[src.0 as usize] {
                    add_edge(w, copy_idx);
                }
                last_readers[src.0 as usize].push(copy_idx);
                // Copy writes its scratch resource.
                for acc in &self.passes[copy_idx].accesses {
                    if acc.access.is_write() {
                        last_writer[acc.resource.0 as usize] = Some(copy_idx);
                    }
                }
            }
            for acc in &self.passes[pidx].accesses {
                let r = acc.resource.0 as usize;
                if acc.access.is_write() {
                    if let Some(w) = last_writer[r] {
                        add_edge(w, pidx);
                    }
                    for &rd in &last_readers[r] {
                        add_edge(rd, pidx);
                    }
                    last_readers[r].clear();
                    last_writer[r] = Some(pidx);
                } else {
                    if let Some(w) = last_writer[r] {
                        add_edge(w, pidx);
                    }
                    last_readers[r].push(pidx);
                }
            }
        }

        // Stable Kahn topological sort (lowest original pass index first).
        let mut ready: VecDeque<usize> = (0..n).filter(|&i| indeg[i] == 0).collect();
        let mut order = Vec::with_capacity(n);
        while let Some(u) = ready.pop_front() {
            order.push(PassId(u as u32));
            for &v in &adj[u] {
                indeg[v] -= 1;
                if indeg[v] == 0 {
                    ready.push_back(v);
                }
            }
        }
        if order.len() != n {
            return Err(GraphError::CycleDetected);
        }

        // Compute transient resource lifetimes [first_step, last_step] in compiled order.
        let mut lifetimes: Vec<Option<(usize, usize)>> = vec![None; self.resources.len()];
        for (step, &pid) in order.iter().enumerate() {
            for acc in &self.passes[pid.0 as usize].accesses {
                let r = acc.resource.0 as usize;
                lifetimes[r] = Some(match lifetimes[r] {
                    None => (step, step),
                    Some((lo, hi)) => (lo.min(step), hi.max(step)),
                });
            }
        }

        // Greedy interval aliasing for transient resources with compatible specs and disjoint
        // [first_step, last_step] intervals.
        let mut physical_specs: Vec<(TargetSpec, Vec<(usize, usize)>)> = Vec::new();
        let mut aliasing: Vec<Option<PhysicalSlot>> = vec![None; self.resources.len()];

        let mut transients: Vec<(usize, usize, usize)> = self
            .resources
            .iter()
            .enumerate()
            .filter_map(|(r, node)| {
                if node.imported {
                    return None;
                }
                let (lo, hi) = lifetimes[r]?;
                Some((lo, hi, r))
            })
            .collect();
        transients.sort_unstable();

        for (lo, hi, r) in transients {
            let spec = self.resources[r].spec;
            let mut assigned = None;
            for (slot_idx, (slot_spec, intervals)) in physical_specs.iter_mut().enumerate() {
                if slot_spec.compatible_with(&spec)
                    && intervals.iter().all(|&(a, b)| hi < a || lo > b)
                {
                    slot_spec.usage |= spec.usage;
                    intervals.push((lo, hi));
                    assigned = Some(PhysicalSlot(slot_idx));
                    break;
                }
            }
            let slot = assigned.unwrap_or_else(|| {
                let idx = physical_specs.len();
                physical_specs.push((spec, vec![(lo, hi)]));
                PhysicalSlot(idx)
            });
            aliasing[r] = Some(slot);
        }

        let passes = order
            .iter()
            .map(|&pid| {
                let p = &self.passes[pid.0 as usize];
                CompiledPass {
                    id: pid,
                    name: p.name,
                    kind: p.kind,
                    accesses: p.accesses.clone(),
                }
            })
            .collect();

        let resources = self
            .resources
            .into_iter()
            .enumerate()
            .map(|(i, r)| CompiledResource {
                id: ResourceId(i as u32),
                name: r.name,
                spec: r.spec,
                imported: r.imported,
                lifetime: lifetimes[i],
                physical_slot: aliasing[i],
            })
            .collect();

        Ok(CompiledGraph {
            passes,
            resources,
            copy_edges,
            physical_slots: physical_specs.into_iter().map(|(s, _)| s).collect(),
        })
    }
}

#[derive(Clone, Debug)]
pub struct CompiledPass {
    pub id: PassId,
    pub name: &'static str,
    pub kind: PassKind,
    pub accesses: Vec<PassAccess>,
}

#[derive(Clone, Debug)]
pub struct CompiledResource {
    pub id: ResourceId,
    pub name: &'static str,
    pub spec: TargetSpec,
    pub imported: bool,
    pub lifetime: Option<(usize, usize)>,
    pub physical_slot: Option<PhysicalSlot>,
}

/// Executable render graph with topological pass order, explicit self-sampling copy edges,
/// and physical transient-target slot assignments.
#[derive(Clone, Debug)]
pub struct CompiledGraph {
    pub passes: Vec<CompiledPass>,
    pub resources: Vec<CompiledResource>,
    pub copy_edges: Vec<CopyEdge>,
    pub physical_slots: Vec<TargetSpec>,
}

impl CompiledGraph {
    pub fn physical_slot_of(&self, resource: ResourceId) -> Option<PhysicalSlot> {
        self.resources
            .get(resource.0 as usize)
            .and_then(|r| r.physical_slot)
    }

    pub fn transient_count(&self) -> usize {
        self.resources
            .iter()
            .filter(|r| !r.imported && r.physical_slot.is_some())
            .count()
    }

    pub fn physical_slot_count(&self) -> usize {
        self.physical_slots.len()
    }
}

/// Physical pool backing aliased transient textures (and self-sampling scratch copies) across
/// frames so compatible passes reuse GPU memory instead of allocating per target ID.
#[derive(Default)]
pub(crate) struct TransientPool<T> {
    slots: Vec<(TargetSpec, u64, Arc<T>)>,
    /// Current frame/pass epoch so active allocations in the same pass do not collide.
    epoch: u64,
    allocations: u64,
    reuses: u64,
}

impl<T> TransientPool<T> {
    pub(crate) fn new() -> Self {
        Self {
            slots: Vec::new(),
            epoch: 1,
            allocations: 0,
            reuses: 0,
        }
    }

    /// Advances the frame epoch, allowing all textures from earlier passes to be aliased again.
    pub(crate) fn begin_frame(&mut self) {
        self.epoch = self.epoch.wrapping_add(1).max(1);
    }

    /// Acquires a texture matching `spec` unused in the current epoch, or allocates one via `make`.
    pub(crate) fn acquire(
        &mut self,
        spec: TargetSpec,
        make: impl FnOnce() -> Option<Arc<T>>,
    ) -> Option<Arc<T>> {
        for (slot_spec, used_epoch, tex) in &mut self.slots {
            if *used_epoch != self.epoch
                && slot_spec.compatible_with(&spec)
                && slot_spec.usage.contains(spec.usage)
            {
                *used_epoch = self.epoch;
                self.reuses += 1;
                return Some(tex.clone());
            }
        }
        let tex = make()?;
        self.allocations += 1;
        self.slots.push((spec, self.epoch, tex.clone()));
        Some(tex)
    }

    /// Releases all pooled textures (for example on device Reset).
    pub(crate) fn clear(&mut self) {
        self.slots.clear();
    }

    #[cfg(test)]
    pub(crate) fn stats(&self) -> (usize, u64, u64) {
        (self.slots.len(), self.allocations, self.reuses)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(w: u32, h: u32, fmt: wgpu::TextureFormat, samples: u32) -> TargetSpec {
        TargetSpec {
            width: w,
            height: h,
            levels: 1,
            format: fmt,
            samples,
            cube: false,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
        }
    }

    #[test]
    fn full_fnv_frame_graph_aliases_transients_and_expands_self_sampling() {
        let mut g = GraphBuilder::new();
        let backbuffer = g.import_resource(
            "backbuffer",
            spec(1920, 1080, wgpu::TextureFormat::Bgra8Unorm, 1),
        );
        let scene_color = g.create_transient(
            "scene_color",
            spec(1920, 1080, wgpu::TextureFormat::Rgba16Float, 4),
        );
        let scene_depth = g.create_transient(
            "scene_depth",
            spec(1920, 1080, wgpu::TextureFormat::Depth24PlusStencil8, 4),
        );
        let shadow_map = g.create_transient(
            "shadow_map",
            spec(512, 512, wgpu::TextureFormat::Depth32Float, 1),
        );
        let water_refl = g.create_transient(
            "water_refl",
            spec(512, 512, wgpu::TextureFormat::Rgba16Float, 1),
        );
        let hiz_depth = g.create_transient(
            "hiz_depth",
            spec(960, 540, wgpu::TextureFormat::R32Float, 1),
        );
        // Two non-overlapping 1920x1080 Rgba16Float 1x post-processing transients should alias.
        let bloom_tmp = g.create_transient(
            "bloom_tmp",
            spec(1920, 1080, wgpu::TextureFormat::Rgba16Float, 1),
        );
        let is_target = g.create_transient(
            "is_target",
            spec(1920, 1080, wgpu::TextureFormat::Rgba16Float, 1),
        );
        let readback_tex = g.create_transient(
            "save_shot",
            spec(1920, 1080, wgpu::TextureFormat::Bgra8Unorm, 1),
        );

        let p_shadow = g.add_pass(
            "shadows",
            PassKind::ShadowMap,
            vec![PassAccess {
                resource: shadow_map,
                access: Access::WriteDepth,
            }],
            vec![],
        );
        let p_world = g.add_pass(
            "world_opaque",
            PassKind::WorldOpaque,
            vec![
                PassAccess {
                    resource: shadow_map,
                    access: Access::ReadSampled,
                },
                PassAccess {
                    resource: scene_color,
                    access: Access::WriteColor,
                },
                PassAccess {
                    resource: scene_depth,
                    access: Access::WriteDepth,
                },
            ],
            vec![],
        );
        let p_hiz = g.add_pass(
            "depth_pyramid",
            PassKind::DepthPyramid,
            vec![
                PassAccess {
                    resource: scene_depth,
                    access: Access::ReadDepth,
                },
                PassAccess {
                    resource: hiz_depth,
                    access: Access::WriteColor,
                },
            ],
            vec![],
        );
        let p_water_refl = g.add_pass(
            "water_reflection",
            PassKind::WaterReflection,
            vec![PassAccess {
                resource: water_refl,
                access: Access::WriteColor,
            }],
            vec![],
        );
        let p_alpha = g.add_pass(
            "world_alpha",
            PassKind::WorldAlpha,
            vec![
                PassAccess {
                    resource: water_refl,
                    access: Access::ReadSampled,
                },
                PassAccess {
                    resource: scene_color,
                    access: Access::WriteColor,
                },
                PassAccess {
                    resource: scene_depth,
                    access: Access::ReadDepth,
                },
            ],
            vec![p_world],
        );
        let p_fp = g.add_pass(
            "first_person",
            PassKind::FirstPerson,
            vec![
                PassAccess {
                    resource: scene_color,
                    access: Access::WriteColor,
                },
                PassAccess {
                    resource: scene_depth,
                    access: Access::WriteDepth,
                },
            ],
            vec![p_alpha],
        );
        let p_sun = g.add_pass(
            "sun_glare_query",
            PassKind::SunOcclusionQuery,
            vec![PassAccess {
                resource: scene_depth,
                access: Access::ReadDepth,
            }],
            vec![p_fp],
        );
        let p_bloom = g.add_pass(
            "imagespace_bloom",
            PassKind::ImageSpace,
            vec![
                PassAccess {
                    resource: scene_color,
                    access: Access::ReadSampled,
                },
                PassAccess {
                    resource: bloom_tmp,
                    access: Access::WriteColor,
                },
            ],
            vec![p_fp],
        );
        let p_water_disp = g.add_pass(
            "imagespace_water_displacement",
            PassKind::ImageSpace,
            vec![
                PassAccess {
                    resource: bloom_tmp,
                    access: Access::ReadSampled,
                },
                PassAccess {
                    resource: is_target,
                    access: Access::WriteColor,
                },
            ],
            vec![],
        );
        // Self-sampling image-space pass (ISWATERDISPLACEMENTTEXOFFSET pattern).
        let p_self_sample = g.add_pass(
            "imagespace_self_sample",
            PassKind::ImageSpace,
            vec![PassAccess {
                resource: is_target,
                access: Access::SelfSampledColor,
            }],
            vec![p_water_disp],
        );
        let p_ui = g.add_pass(
            "ui",
            PassKind::Ui,
            vec![
                PassAccess {
                    resource: is_target,
                    access: Access::ReadSampled,
                },
                PassAccess {
                    resource: backbuffer,
                    access: Access::WriteColor,
                },
            ],
            vec![p_self_sample, p_sun],
        );
        let p_readback = g.add_pass(
            "cpu_readback",
            PassKind::CpuReadback,
            vec![
                PassAccess {
                    resource: backbuffer,
                    access: Access::CopySrc,
                },
                PassAccess {
                    resource: readback_tex,
                    access: Access::CopyDst,
                },
            ],
            vec![p_ui],
        );
        let p_present = g.add_pass(
            "present",
            PassKind::Present,
            vec![PassAccess {
                resource: backbuffer,
                access: Access::ReadSampled,
            }],
            vec![p_readback],
        );

        let compiled = g.compile().expect("valid graph");
        // Verify self-sample copy edge inserted immediately before `p_self_sample`.
        assert_eq!(compiled.copy_edges.len(), 1);
        assert_eq!(compiled.copy_edges[0].before_pass, p_self_sample);
        assert_eq!(compiled.copy_edges[0].src, is_target);

        let pos = |id: PassId| {
            compiled
                .passes
                .iter()
                .position(|p| p.id == id)
                .expect("pass present")
        };
        assert!(pos(p_shadow) < pos(p_world));
        assert!(pos(p_world) < pos(p_hiz));
        assert!(pos(p_water_refl) < pos(p_alpha));
        assert!(pos(p_alpha) < pos(p_fp));
        assert!(pos(p_fp) < pos(p_bloom));
        assert!(pos(p_bloom) < pos(p_water_disp));
        assert!(pos(p_water_disp) < pos(p_self_sample));
        assert!(pos(p_self_sample) < pos(p_ui));
        assert!(pos(p_ui) < pos(p_readback));
        assert!(pos(p_readback) < pos(p_present));

        // The synthetic SelfSampleCopy pass must run after `p_water_disp` and before `p_self_sample`.
        let copy_pos = compiled
            .passes
            .iter()
            .position(|p| p.kind == PassKind::SelfSampleCopy)
            .expect("copy pass");
        assert!(pos(p_water_disp) < copy_pos && copy_pos < pos(p_self_sample));

        // Transient aliasing: `bloom_tmp` (alive during p_bloom..p_water_disp) and the
        // `self_sample_scratch` (alive during copy..p_self_sample) share the same format/size/1x
        // and non-overlapping lifetimes, so they MUST alias onto the same physical slot!
        let scratch_id = compiled.copy_edges[0].scratch;
        assert_eq!(
            compiled.physical_slot_of(bloom_tmp),
            compiled.physical_slot_of(scratch_id),
            "non-overlapping compatible transients must alias"
        );
        assert!(compiled.physical_slot_count() < compiled.transient_count());
    }

    #[test]
    fn cycle_detection_rejects_cyclic_graph() {
        let mut g = GraphBuilder::new();
        let a = g.add_pass("a", PassKind::WorldOpaque, vec![], vec![PassId(1)]);
        let _b = g.add_pass("b", PassKind::Ui, vec![], vec![a]);
        assert_eq!(g.compile().unwrap_err(), GraphError::CycleDetected);
    }

    #[test]
    fn transient_pool_reuses_textures_across_frames() {
        let mut pool: TransientPool<u32> = TransientPool::new();
        let s = spec(512, 512, wgpu::TextureFormat::Rgba16Float, 1);
        let a1 = pool.acquire(s, || Some(Arc::new(1))).unwrap();
        let a2 = pool.acquire(s, || Some(Arc::new(2))).unwrap();
        assert_ne!(*a1, *a2, "same epoch must not collide");
        pool.begin_frame();
        let b1 = pool.acquire(s, || Some(Arc::new(3))).unwrap();
        assert_eq!(*b1, *a1, "next epoch must reuse existing slot");
        assert_eq!(pool.stats(), (2, 2, 1));
    }
}
