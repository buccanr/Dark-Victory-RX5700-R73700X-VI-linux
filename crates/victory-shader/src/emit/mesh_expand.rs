//! A compute meshlet and a vertex shader which pulls its triangle corners,
//! for hosts without mesh shaders (after ITzNomadic/VIctory, from
//! DanShag/deVIant, GPLv3).
//! The device buffer contains one fixed-size record per dispatched group.

use super::HostShader;
use super::bitcode::{Attr, Bin, Cast, Term, V, pred};
use super::container::SigElement;
use super::shader::Shader;
use crate::ShaderError;
use crate::native::{HwStage, StageIo};

/// The compute UAV and the raster vertex SRV in the translator's root space.
pub const SLOT_MESH_DATA: u8 = 251;
pub(super) const CULLED: u32 = 1 << 31;
/// A group record's header before its allocation request writes it: no
/// counts known, every declared slot taken as it is.
pub(super) const NO_COUNTS: u32 = u32::MAX;

/// Whether the expansion honours the counts the program asks for at run
/// time (`VICTORY_MESH_COUNTS=1`; part of the shader cache key).
///
/// The console's mesh stage sends its vertex and primitive counts with one
/// lane's `s_sendmsg` GS_ALLOC_REQ (m0 = vertices | primitives << 12) and
/// the hardware drops what lanes past them export. The expansion drew every
/// declared slot a lane exported, so a program that exports from all lanes
/// and leans on that drop had its extra primitives drawn: long triangles
/// from real corners to whatever the lanes past the count held (the Series S
/// stretched slabs, 2026-12-01). With the switch each group record starts
/// with a header word the request fills in, and the drawing vertex shader
/// culls primitives past the primitive count and corners past the vertex
/// count.
/// Allocation requests whose counts a translation wrote to its header
/// (tests read it: does every program send its counts where we see it?).
pub static COUNTS_WRITTEN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub(super) fn honour_counts() -> bool {
    std::env::var_os("VICTORY_MESH_COUNTS").is_some_and(|v| v == "1")
}
const CLIP_VECTOR_0: u32 = 1 << 22;

pub struct MeshExpansion {
    pub compute: HostShader,
    pub vertex: HostShader,
    pub bytes_per_group: u32,
    pub vertices_per_group: u32,
}

#[derive(Clone, Copy)]
pub(super) struct Layout {
    pub bytes_per_group: u32,
    pub vertices: u32,
    pub primitives: u32,
    pub clip_columns: u8,
    vertex_stride: u32,
    /// Bytes before the primitives: 4 with a counts header
    /// ([`honour_counts`]), else 0.
    pub head: u32,
}

impl Layout {
    pub(super) fn new(
        io: &StageIo,
        outputs: &[SigElement],
        prims: &[SigElement],
    ) -> Result<Self, ShaderError> {
        let unsupported = |what| ShaderError::Unsupported { offset: 0, what };
        let StageIo::Ms(mesh) = io else {
            return Err(unsupported("mesh expansion of a non-mesh program"));
        };
        if mesh.topology != 2
            || mesh.lds_bytes != 0
            || !prims.is_empty()
            || !(1..=128).contains(&mesh.threads)
            || !(1..=256).contains(&mesh.max_vertices)
            || !(1..=256).contains(&mesh.max_primitives)
            || outputs
                .iter()
                .any(|e| !matches!(e.kind, 0 | 3 | 6) || e.row.is_none_or(|r| r >= 32))
            || !outputs
                .iter()
                .any(|e| e.kind == 3 && e.comp == 9 && e.col == 0 && e.cols == 4)
        {
            return Err(unsupported(
                "mesh expansion requires triangle output, a position and no LDS or primitive attributes",
            ));
        }
        // PA_CL_VS_OUT_CNTL: a dense set of enabled clip planes in the
        // first distance vector, with no preceding miscellaneous export.
        // The existing pos1 mapping uses this order. Match the physical
        // mask to the DXIL signature before relying on it.
        let mut clip = outputs.iter().filter(|e| e.kind == 6);
        let clip_columns = match clip.next() {
            None if mesh.clip_cntl == 0 => 0,
            Some(e)
                if e.comp == 9
                    && !e.half
                    && e.index == 0
                    && (1..=4).contains(&e.cols)
                    && clip.next().is_none()
                    && mesh.clip_cntl == (CLIP_VECTOR_0 | ((1u32 << e.cols) - 1)) =>
            {
                e.cols
            }
            _ => {
                return Err(unsupported(
                    "a mesh clip mask outside the first packed distance vector",
                ));
            }
        };
        let rows = outputs.iter().filter_map(|e| e.row).max().unwrap_or(0) + 1;
        let vertex_stride = (1 + u32::from(clip_columns != 0)) * 4 + rows * 16;
        let head = if honour_counts() { 4 } else { 0 };
        Ok(Self {
            head,
            bytes_per_group: head + mesh.max_primitives * 4 + mesh.max_vertices * vertex_stride,
            vertices: mesh.max_vertices,
            primitives: mesh.max_primitives,
            clip_columns,
            vertex_stride,
        })
    }

    pub(super) fn group_base(self, s: &mut Shader, group: V) -> V {
        let stride = s.m.i32(self.bytes_per_group);
        s.m.bin(s.entry, Bin::Mul, group, stride)
    }

    pub(super) fn primitive_at(self, s: &mut Shader, block: usize, base: V, primitive: V) -> V {
        offset(s, block, base, primitive, 4, self.head)
    }

    /// The group's counts header ([`honour_counts`]); only with `head`.
    pub(super) fn header_at(self, base: V) -> V {
        base
    }

    /// The first dword is zero until this invocation exports all of position.
    pub(super) fn vertex_at(self, s: &mut Shader, block: usize, base: V, vertex: V) -> V {
        offset(
            s,
            block,
            base,
            vertex,
            self.vertex_stride,
            self.head + self.primitives * 4,
        )
    }

    pub(super) fn component(self, e: &SigElement, col: u8) -> u32 {
        4 * (1 + u32::from(self.clip_columns != 0))
            + e.row.expect("packed mesh output") * 16
            + u32::from(e.col + col) * 4
    }

    pub(super) fn clear_vertex(self, s: &mut Shader, block: usize, at: V) {
        let zero = s.m.i32(0);
        if self.clip_columns == 0 {
            write(s, block, at, zero);
        } else {
            write_words(s, block, at, &[zero, zero]);
        }
    }
}

fn offset(s: &mut Shader, block: usize, base: V, index: V, stride: u32, tail: u32) -> V {
    let stride = s.m.i32(stride);
    let step = s.m.bin(block, Bin::Mul, index, stride);
    let at = s.m.bin(block, Bin::Add, base, step);
    let tail = s.m.i32(tail);
    s.m.bin(block, Bin::Add, at, tail)
}

pub(super) fn write(s: &mut Shader, block: usize, at: V, value: V) {
    write_words(s, block, at, &[value]);
}

pub(super) fn write_words(s: &mut Shader, block: usize, at: V, values: &[V]) {
    let output = s.root_uav_handle(SLOT_MESH_DATA);
    let undef = s.m.undef(s.t.i32);
    let mut words = [undef; 4];
    words[..values.len()].copy_from_slice(values);
    let (mask, alignment) = (s.m.i8((1 << values.len()) - 1), s.m.i32(4));
    s.op(
        block,
        "rawBufferStore.i32",
        Attr::NoUnwind,
        s.t.void,
        140,
        &[
            output, at, undef, words[0], words[1], words[2], words[3], mask, alignment,
        ],
    );
}

fn load(s: &mut Shader, block: usize, at: V, mask: u8) -> V {
    let input = s.root_srv_handle(SLOT_MESH_DATA);
    let undef = s.m.undef(s.t.i32);
    let (mask, alignment) = (s.m.i8(mask), s.m.i32(4));
    s.op(
        block,
        "rawBufferLoad.f32",
        Attr::ReadOnly,
        s.t.res_ret,
        139,
        &[input, at, undef, mask, alignment],
    )
}

fn word(s: &mut Shader, block: usize, loaded: V, index: u32) -> V {
    let value = s.m.extract(block, loaded, index);
    s.m.cast(block, Cast::Bitcast, value, s.t.i32)
}

fn read(s: &mut Shader, block: usize, at: V) -> V {
    let loaded = load(s, block, at, 1);
    word(s, block, loaded, 0)
}

/// VertexID selects the corner and InstanceID selects the meshlet. Every
/// corner makes the same validity decision, including the vertex-written
/// masks, so an invalid primitive always has zero area. With `passed`
/// (barycentrics without host support, after cyberclanker/victory-rhi
/// 30438d1) it also writes the barycentrics a pixel shader reads
/// (`lower::BARY_NAME`): corner `vertex % 3` has weight 1, in both rows.
pub(super) fn vertex_shader(layout: Layout, outputs: Vec<SigElement>, passed: bool) -> HostShader {
    let mut s = Shader::new(false);
    s.outputs = outputs;
    for (row, (name, kind)) in [("SV_VertexID", 1), ("SV_InstanceID", 2)]
        .into_iter()
        .enumerate()
    {
        s.inputs.push(SigElement {
            name: name.into(),
            index: 0,
            kind,
            comp: 5,
            interp: 0,
            row: Some(row as u32),
            col: 0,
            cols: 1,
            usage: 1,
            half: false,
        });
    }
    let b = s.entry;
    let mut id = |slot| {
        let args = [s.m.i32(slot), s.m.i32(0), s.m.i8(0), s.m.undef(s.t.i32)];
        s.op(b, "loadInput.i32", Attr::ReadNone, s.t.i32, 4, &args)
    };
    let (vertex, group) = (id(0), id(1));
    let base = layout.group_base(&mut s, group);
    let three = s.m.i32(3);
    let primitive = s.m.bin(b, Bin::UDiv, vertex, three);
    let corner = s.m.bin(b, Bin::URem, vertex, three);
    let primitive_at = layout.primitive_at(&mut s, b, base, primitive);
    let packed = read(&mut s, b, primitive_at);
    let zero = s.m.i32(0);
    let one_f = s.m.i32(1f32.to_bits());
    let mut limit = s.m.i32(layout.vertices);
    let mask = s.m.i32(0x1ff);
    let mut prim_ok = s.m.cmp(b, pred::SGE, packed, zero);
    if layout.head != 0 {
        // The counts the program asked for (`NO_COUNTS` while none came):
        // primitives past its primitive count and corners past its vertex
        // count are not drawn, as the console's hardware drops them.
        let header = layout.header_at(base);
        let counts = read(&mut s, b, header);
        let none = s.m.i32(NO_COUNTS);
        let known = s.m.cmp(b, pred::NE, counts, none);
        let twelve_bits = s.m.i32(0xfff);
        let vertices = s.m.bin(b, Bin::And, counts, twelve_bits);
        let twelve = s.m.i32(12);
        let primitives = s.m.bin(b, Bin::LShr, counts, twelve);
        let primitives = s.m.bin(b, Bin::And, primitives, twelve_bits);
        let inside = s.m.cmp(b, pred::IULT, primitive, primitives);
        let not_known = s.m.cmp(b, pred::EQ, counts, none);
        let inside = s.m.bin(b, Bin::Or, inside, not_known);
        prim_ok = s.m.bin(b, Bin::And, prim_ok, inside);
        let fewer = s.m.cmp(b, pred::IULT, vertices, limit);
        let fewer = s.m.bin(b, Bin::And, fewer, known);
        limit = s.m.select(b, fewer, vertices, limit);
    }

    let check_corners = s.m.new_block();
    let emit_valid = s.m.new_block();
    let emit_degenerate = s.m.new_block();
    let done = s.m.new_block();
    s.m.terminate(b, Term::CondBr(prim_ok, check_corners, emit_degenerate));

    let mut valid: Option<V> = None;
    let mut at = layout.vertex_at(&mut s, check_corners, base, zero);
    for k in 0..3 {
        let shift = s.m.i32(k * 10);
        let shifted = s.m.bin(check_corners, Bin::LShr, packed, shift);
        let index = s.m.bin(check_corners, Bin::And, shifted, mask);
        let in_bounds = s.m.cmp(check_corners, pred::IULT, index, limit);
        let safe = s.m.select(check_corners, in_bounds, index, zero);
        let address = layout.vertex_at(&mut s, check_corners, base, safe);
        let loaded = load(
            &mut s,
            check_corners,
            address,
            if layout.clip_columns == 0 { 1 } else { 3 },
        );
        let mut written = word(&mut s, check_corners, loaded, 0);
        if layout.clip_columns != 0 {
            let clip_written = word(&mut s, check_corners, loaded, 1);
            written = s.m.bin(check_corners, Bin::And, written, clip_written);
        }
        let written = s.m.cmp(check_corners, pred::NE, written, zero);
        let reachable = s.m.bin(check_corners, Bin::And, in_bounds, written);
        valid = Some(match valid {
            None => reachable,
            Some(prev) => s.m.bin(check_corners, Bin::And, prev, reachable),
        });
        let k = s.m.i32(k);
        let select = s.m.cmp(check_corners, pred::EQ, corner, k);
        at = s.m.select(check_corners, select, address, at);
    }
    s.m.terminate(
        check_corners,
        Term::CondBr(valid.expect("three corners"), emit_valid, emit_degenerate),
    );

    for id in 0..s.outputs.len() {
        let e = &mut s.outputs[id];
        e.usage = (1 << e.cols) - 1;
        let cols = e.cols;
        let float = e.comp == 9;
        let position = e.kind == 3;
        let offset = s.m.i32(layout.component(&s.outputs[id], 0));
        // A signature element's components occupy consecutive dwords.
        let address = s.m.bin(emit_valid, Bin::Add, at, offset);
        let loaded = load(&mut s, emit_valid, address, (1 << cols) - 1);
        for col in 0..cols {
            let val = word(&mut s, emit_valid, loaded, col.into());
            let (name, val) = if float {
                (
                    "storeOutput.f32",
                    s.m.cast(emit_valid, Cast::Bitcast, val, s.t.f32),
                )
            } else {
                ("storeOutput.i32", val)
            };
            let args = [s.m.i32(id as u32), zero, s.m.i8(col), val];
            s.op(emit_valid, name, Attr::NoUnwind, s.t.void, 5, &args);
        }
        // Degenerate path: zero-area triangle with no buffer loads.
        for col in 0..cols {
            let val = if position && col == 3 { one_f } else { zero };
            let (name, val) = if float {
                (
                    "storeOutput.f32",
                    s.m.cast(emit_degenerate, Cast::Bitcast, val, s.t.f32),
                )
            } else {
                ("storeOutput.i32", val)
            };
            let args = [s.m.i32(id as u32), zero, s.m.i8(col), val];
            s.op(emit_degenerate, name, Attr::NoUnwind, s.t.void, 5, &args);
        }
    }
    s.m.terminate(emit_valid, Term::Br(done));
    s.m.terminate(emit_degenerate, Term::Br(done));
    if passed {
        // Both paths: a degenerate triangle has no area to shade.
        let first = s.outputs.len() as u32;
        for n in 0..2u32 {
            s.outputs.push(SigElement {
                name: super::lower::BARY_NAME.into(),
                index: n,
                kind: 0,
                comp: 9,
                interp: [2, 4][n as usize],
                row: Some(super::lower::BARY_ROW + n),
                col: 0,
                cols: 3,
                usage: 7,
                half: false,
            });
            for col in 0..3u32 {
                let k = s.m.i32(col);
                let is = s.m.cmp(done, pred::EQ, corner, k);
                let (one, none) = (s.m.f32(1f32.to_bits()), s.m.f32(0));
                let weight = s.m.select(done, is, one, none);
                let args = [s.m.i32(first + n), zero, s.m.i8(col as u8), weight];
                s.op(done, "storeOutput.f32", Attr::NoUnwind, s.t.void, 5, &args);
            }
        }
    }
    s.m.terminate(done, Term::Ret);
    HostShader {
        stage: HwStage::Vs,
        dxil: s.finish(),
        user_data: Vec::new(),
        samplers: Vec::new(),
        static_samplers: Vec::new(),
        root_cbvs: Vec::new(),
        root_srvs: vec![SLOT_MESH_DATA],
        root_uavs: Vec::new(),
        root_indexed_views: Vec::new(),
        buffer_writes: Some(Vec::new()),
    }
}
