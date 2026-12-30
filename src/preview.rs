//! The model picker's and top-left HUD's animated preview: a software render
//! of the selected model into the GUI atlas through a dynamic texture.
//!
//! The mod draws the preview itself because `GuiEntityView` renders the local
//! player entity — the vanilla skin — and the world-side `render_player_pre`
//! hook never fires for screen previews. The current animation's bone matrices
//! are rasterised (orthographic front-quarter view, painter-sorted textured
//! quads, one Lambert term) at a resolution close to the screen's physical
//! pixels so the preview stays crisp.
//!
//! Geometry gathering, stable depth runs and rasterisation are bounded per
//! tick. All geometry uses the same captured pose.

use crate::geo::Model;
use crate::math::Affine;
use crate::physics::PhysicsBank;
use crate::render::{self, PoseInput};

const LIGHT: [f32; 3] = [-0.3, 0.8, 0.6];

/// One projected textured quad, copied out so a `RasterJob` owns no borrows
/// of the model's animation data.
#[derive(Clone, Copy)]
struct ScreenQuad {
    corners: [[f32; 2]; 4],
    uv: [f32; 4],
    shade: f32,
    /// Approximate fill cost in pixels, used to divide work across ticks.
    cost: u32,
}

/// A snapshot of one preview pose. Geometry and painter-order work continue
/// incrementally through `step`; no model geometry is cloned.
pub struct RasterJob {
    width: u32,
    height: u32,
    gather: Option<Gather>,
    projection: Option<Projection>,
    quads: Vec<ViewQuad>,
    sorted_until: usize,
    heads: std::collections::BinaryHeap<RunHead>,
    next: usize,
    pixels: Vec<u8>,
}

impl RasterJob {
    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    /// Advance one bounded geometry/sort/raster slice; true only after all
    /// pixels are ready. The old image remains published until completion.
    pub fn step(&mut self, model: &Model, texture: Option<(&[u8], u32, u32)>, budget: u32) -> bool {
        if let Some(gather) = &mut self.gather {
            let done = gather.advance(model, &mut self.quads, GEOMETRY_BUDGET);
            if done {
                self.projection = gather.projection(self.width, self.height);
                self.gather = None;
            }
            // Stable sort each complete run immediately. Each traversal can
            // fill at most one new full run, rather than sorting the entire
            // large rig in a single expensive client tick.
            while self.quads.len() - self.sorted_until >= GEOMETRY_BUDGET
                || (done && self.sorted_until < self.quads.len())
            {
                let start = self.sorted_until;
                let end = (start + GEOMETRY_BUDGET).min(self.quads.len());
                self.quads[start..end].sort_by(depth_order);
                self.heads.push(RunHead::new(start, end, &self.quads));
                self.sorted_until = end;
            }
            if !done || self.quads.len() > GEOMETRY_BUDGET {
                return false;
            }
        }
        if self.pixels.len() < (self.width as usize) * (self.height as usize) * 4 {
            self.pixels
                .resize((self.width as usize) * (self.height as usize) * 4, 0);
        }
        let Some(projection) = self.projection else {
            return true;
        };
        let mut spent = 0u32;
        let start = self.next;
        while self.next - start < GEOMETRY_BUDGET {
            let Some(head) = self.heads.peek().copied() else {
                break;
            };
            let quad = projection.screen(&self.quads[head.index], self.width, self.height);
            if spent > 0 && spent.saturating_add(quad.cost) > budget {
                break;
            }
            // Corner UVs for [TR, TL, BL, BR]: the rect's four corners.
            let corner_uvs = [
                (quad.uv[2], quad.uv[1]),
                (quad.uv[0], quad.uv[1]),
                (quad.uv[0], quad.uv[3]),
                (quad.uv[2], quad.uv[3]),
            ];
            let mut frame = Frame {
                width: self.width,
                height: self.height,
                pixels: &mut self.pixels,
                texture,
            };
            frame.quad(&quad.corners, &corner_uvs, quad.shade);
            spent = spent.saturating_add(quad.cost.max(1));
            if head.index + 1 < head.end {
                // Replace the head in-place: at most one heap sift per face.
                *self.heads.peek_mut().expect("nonempty run heap") =
                    RunHead::new(head.index + 1, head.end, &self.quads);
            } else {
                self.heads.pop();
            }
            self.next += 1;
        }
        self.heads.is_empty()
    }

    pub fn into_pixels(self) -> Vec<u8> {
        self.pixels
    }
}

/// Renders `model` with `rgba` (tex_w × tex_h, row by row from the top left)
/// into an `out_w × out_h` RGBA buffer: an animated front-quarter view at the
/// current animation tick. Quads sample their rectangle from the texture and
/// shade by a fixed light; quads without a texture come out warm gray.
pub fn render(
    model: &Model,
    layers: &[render::ActiveLayer],
    pose: &PoseInput,
    physics: &mut PhysicsBank,
    rgba: Option<(&[u8], u32, u32)>,
    out_w: u32,
    out_h: u32,
    hidden: Option<&[usize]>,
) -> Vec<u8> {
    let mut job = prepare(model, layers, pose, physics, out_w, out_h, hidden);
    while !job.step(model, rgba, u32::MAX) {}
    job.into_pixels()
}

/// Maximum number of geometry traversal units per tick. An empty bone/cube
/// also costs a unit, so pathological sparse rigs cannot monopolize a tick.
const GEOMETRY_BUDGET: usize = 2048;

struct ViewQuad {
    corners: [[f32; 2]; 4],
    depth: f32,
    uv: [f32; 4],
    shade: f32,
}

// Each run is stable-sorted using the original depth comparison. Earlier runs
// win equal-depth ties, which is equivalent to stable sort of the whole list.
fn depth_order(a: &ViewQuad, b: &ViewQuad) -> std::cmp::Ordering {
    let a = if a.depth.is_nan() {
        f32::NEG_INFINITY
    } else {
        a.depth
    };
    let b = if b.depth.is_nan() {
        f32::NEG_INFINITY
    } else {
        b.depth
    };
    b.partial_cmp(&a).unwrap_or(std::cmp::Ordering::Equal)
}
#[derive(Clone, Copy)]
struct RunHead {
    index: usize,
    end: usize,
    depth: f32,
}
impl RunHead {
    fn new(index: usize, end: usize, quads: &[ViewQuad]) -> Self {
        Self {
            index,
            end,
            depth: quads[index].depth,
        }
    }
}
impl Ord for RunHead {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // NaN cannot represent a drawable depth. Use a deterministic
        // fallback for malformed input, rather than an invalid heap order.
        let a = if self.depth.is_nan() {
            f32::NEG_INFINITY
        } else {
            self.depth
        };
        let b = if other.depth.is_nan() {
            f32::NEG_INFINITY
        } else {
            other.depth
        };
        a.partial_cmp(&b)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| other.index.cmp(&self.index))
    }
}
impl PartialOrd for RunHead {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl PartialEq for RunHead {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl Eq for RunHead {}

#[derive(Clone, Copy)]
struct Projection {
    scale: f32,
    centre_x: f32,
    centre_y: f32,
}

impl Projection {
    fn screen(self, quad: &ViewQuad, width: u32, height: u32) -> ScreenQuad {
        let Self {
            scale,
            centre_x,
            centre_y,
        } = self;
        let w_f = width as f32;
        let h_f = height as f32;
        let project =
            |corner: [f32; 2]| [centre_x + corner[0] * scale, centre_y - corner[1] * scale];
        let corners = [
            project(quad.corners[0]),
            project(quad.corners[1]),
            project(quad.corners[2]),
            project(quad.corners[3]),
        ];
        let mut bx0 = f32::INFINITY;
        let mut bx1 = f32::NEG_INFINITY;
        let mut by0 = f32::INFINITY;
        let mut by1 = f32::NEG_INFINITY;
        for corner in &corners {
            bx0 = bx0.min(corner[0]);
            bx1 = bx1.max(corner[0]);
            by0 = by0.min(corner[1]);
            by1 = by1.max(corner[1]);
        }
        bx0 = bx0.max(0.0).floor();
        bx1 = bx1.min(w_f - 1.0).ceil();
        by0 = by0.max(0.0).floor();
        by1 = by1.min(h_f - 1.0).ceil();
        let area = if bx1 >= bx0 && by1 >= by0 {
            ((bx1 - bx0 + 1.0) * (by1 - by0 + 1.0)) as u32
        } else {
            0
        };
        ScreenQuad {
            corners,
            uv: quad.uv,
            shade: quad.shade,
            cost: area.max(8),
        }
    }
}

struct Gather {
    world: Vec<Affine>,
    visible: Vec<bool>,
    blocked: Option<Vec<bool>>,
    camera: Affine,
    light: [f32; 3],
    bone: usize,
    cube: usize,
    face: usize,
    bounds: [f32; 4],
    matrix: Option<Affine>,
}

impl Gather {
    fn advance(&mut self, model: &Model, quads: &mut Vec<ViewQuad>, limit: usize) -> bool {
        let mut remaining = limit;
        while self.bone < model.bones.len() && remaining > 0 {
            let index = self.bone;
            let bone = &model.bones[index];
            if bone.never_render
                || !self.visible.get(index).copied().unwrap_or(true)
                || self
                    .blocked
                    .as_ref()
                    .is_some_and(|mask| mask.get(index).copied().unwrap_or(false))
                || self.cube >= bone.cubes.len()
            {
                self.bone += 1;
                self.cube = 0;
                self.face = 0;
                self.matrix = None;
                remaining -= 1;
                continue;
            }
            let cube = &bone.cubes[self.cube];
            if self.face >= cube.quads.len() {
                self.cube += 1;
                self.face = 0;
                self.matrix = None;
                remaining -= 1;
                continue;
            }
            let matrix = *self
                .matrix
                .get_or_insert_with(|| self.world[index].mul(&cube.matrix()));
            let quad = view_quad(&cube.quads[self.face], matrix, self.camera, self.light);
            for corner in &quad.corners {
                self.bounds[0] = self.bounds[0].min(corner[0]);
                self.bounds[1] = self.bounds[1].max(corner[0]);
                self.bounds[2] = self.bounds[2].min(corner[1]);
                self.bounds[3] = self.bounds[3].max(corner[1]);
            }
            quads.push(quad);
            self.face += 1;
            remaining -= 1;
        }
        self.bone >= model.bones.len()
    }

    fn projection(&self, out_w: u32, out_h: u32) -> Option<Projection> {
        let [x_min, x_max, y_min, y_max] = self.bounds;
        if !x_min.is_finite() {
            return None;
        }
        let (x_span, y_span) = ((x_max - x_min).max(1e-4), (y_max - y_min).max(1e-4));
        let scale = ((out_w as f32 * 0.86) / x_span).min((out_h as f32 * 0.86) / y_span);
        let centre_x = out_w as f32 / 2.0 - (x_min + x_max) / 2.0 * scale;
        let centre_y = out_h as f32 / 2.0 + (y_min + y_max) / 2.0 * scale;

        Some(Projection {
            scale,
            centre_x,
            centre_y,
        })
    }
}

fn view_quad(quad: &crate::geo::Quad, matrix: Affine, camera: Affine, light: [f32; 3]) -> ViewQuad {
    let mut view = [[0.0f32; 3]; 4];
    for (corner, source) in view.iter_mut().zip(quad.corners) {
        let point = matrix.point(source);
        *corner = camera.point(point);
    }
    let a = view[0];
    let b = view[1];
    let c = view[2];
    let d = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
    let e = [c[0] - a[0], c[1] - a[1], c[2] - a[2]];
    let n = [
        d[1] * e[2] - d[2] * e[1],
        d[2] * e[0] - d[0] * e[2],
        d[0] * e[1] - d[1] * e[0],
    ];
    let length = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
    let normal_view = if length > 1e-9 {
        [n[0] / length, n[1] / length, n[2] / length]
    } else {
        [0.0, 0.0, 1.0]
    };
    let dot = normal_view[0] * light[0] + normal_view[1] * light[1] + normal_view[2] * light[2];
    let shade = 0.45 + 0.55 * dot.clamp(0.0, 1.0);
    ViewQuad {
        corners: [
            [view[0][0], view[0][1]],
            [view[1][0], view[1][1]],
            [view[2][0], view[2][1]],
            [view[3][0], view[3][1]],
        ],
        depth: (a[2] + b[2] + c[2] + view[3][2]) * 0.25,
        uv: quad.uv,
        shade,
    }
}

/// Snapshot a single pose, then gather, sort and rasterise across ticks.
/// The caller must supply the same immutable geometry for the lifetime of
/// the job; callers already discard jobs when the model/texture is replaced.
pub fn prepare(
    model: &Model,
    layers: &[render::ActiveLayer],
    pose: &PoseInput,
    physics: &mut PhysicsBank,
    out_w: u32,
    out_h: u32,
    hidden: Option<&[usize]>,
) -> RasterJob {
    let gather = if out_w == 0 || out_h == 0 {
        None
    } else {
        let (world, visible, _) = render::bone_matrices(model, layers, pose, physics);
        Some(Gather {
            world,
            visible,
            blocked: hidden.map(|roots| render::subtree_mask(model, roots)),
            camera: Affine::rotate_y(-25.0f32.to_radians())
                .mul(&Affine::rotate_x(-5.0f32.to_radians())),
            light: normalize(LIGHT),
            bone: 0,
            cube: 0,
            face: 0,
            matrix: None,
            bounds: [
                f32::INFINITY,
                f32::NEG_INFINITY,
                f32::INFINITY,
                f32::NEG_INFINITY,
            ],
        })
    };
    RasterJob {
        width: out_w,
        height: out_h,
        gather,
        projection: None,
        quads: Vec::with_capacity(4096),
        sorted_until: 0,
        heads: std::collections::BinaryHeap::new(),
        next: 0,
        pixels: Vec::new(),
    }
}

fn normalize(vector: [f32; 3]) -> [f32; 3] {
    let length = (vector[0] * vector[0] + vector[1] * vector[1] + vector[2] * vector[2]).sqrt();
    if length > 1e-9 {
        [vector[0] / length, vector[1] / length, vector[2] / length]
    } else {
        [0.0, 1.0, 0.0]
    }
}

/// A tiny RGBA8 framebuffer with an affine scanline quad rasterizer.
struct Frame<'a> {
    width: u32,
    height: u32,
    pixels: &'a mut [u8],
    texture: Option<(&'a [u8], u32, u32)>,
}

impl<'a> Frame<'a> {
    /// Rasterizes one quad as two triangles, splitting along the longest
    /// diagonal, sampling the texture nearest at the affine-mapped UV.
    fn quad(&mut self, screen: &[[f32; 2]; 4], corner_uvs: &[(f32, f32); 4], shade: f32) {
        // Split [TR, TL, BL, BR] along TR-BL: (0,1,2) and (0,2,3).
        self.triangle(
            screen[0],
            screen[1],
            screen[2],
            corner_uvs[0],
            corner_uvs[1],
            corner_uvs[2],
            shade,
        );
        self.triangle(
            screen[0],
            screen[2],
            screen[3],
            corner_uvs[0],
            corner_uvs[2],
            corner_uvs[3],
            shade,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn triangle(
        &mut self,
        a: [f32; 2],
        b: [f32; 2],
        c: [f32; 2],
        ua: (f32, f32),
        ub: (f32, f32),
        uc: (f32, f32),
        shade: f32,
    ) {
        let width = self.width as i32;
        let height = self.height as i32;
        let x_min = a[0].min(b[0]).min(c[0]).floor().max(0.0) as i32;
        let x_max = a[0].max(b[0]).max(c[0]).ceil().min((width - 1) as f32) as i32;
        let y_min = a[1].min(b[1]).min(c[1]).floor().max(0.0) as i32;
        let y_max = a[1].max(b[1]).max(c[1]).ceil().min((height - 1) as f32) as i32;
        if x_min > x_max || y_min > y_max {
            return;
        }
        let edge = |px: f32, py: f32, from: [f32; 2], to: [f32; 2]| {
            (to[0] - from[0]) * (py - from[1]) - (to[1] - from[1]) * (px - from[0])
        };
        let area = edge(c[0], c[1], a, b);
        if area.abs() < 1e-9 {
            return;
        }
        let (tex, tex_w, tex_h) = match self.texture {
            Some((tex, w, h)) if w > 0 && h > 0 => (tex, w, h),
            _ => {
                self.flat_triangle(a, b, c, shade, x_min, x_max, y_min, y_max, area);
                return;
            }
        };
        let tw = tex_w as usize;
        let th = tex_h as usize;
        if tex.len() < tw * th * 4 {
            self.flat_triangle(a, b, c, shade, x_min, x_max, y_min, y_max, area);
            return;
        }
        let inv_area = 1.0 / area;
        let edge_terms = |from: [f32; 2], to: [f32; 2]| -> (f32, f32, f32) {
            let ax = -(to[1] - from[1]) * inv_area;
            let ay = (to[0] - from[0]) * inv_area;
            let cc = ((to[1] - from[1]) * from[0] - (to[0] - from[0]) * from[1]) * inv_area;
            (ax, ay, cc)
        };
        let (e0x, e0y, e0c) = edge_terms(b, c);
        let (e1x, e1y, e1c) = edge_terms(c, a);
        let (e2x, e2y, e2c) = edge_terms(a, b);

        let px0 = x_min as f32 + 0.5;
        let py0 = y_min as f32 + 0.5;
        let mut row_w0 = e0x * px0 + e0y * py0 + e0c;
        let mut row_w1 = e1x * px0 + e1y * py0 + e1c;
        let mut row_w2 = e2x * px0 + e2y * py0 + e2c;

        let du_dx = ua.0 * e0x + ub.0 * e1x + uc.0 * e2x;
        let dv_dx = ua.1 * e0x + ub.1 * e1x + uc.1 * e2x;
        let du_dy = ua.0 * e0y + ub.0 * e1y + uc.0 * e2y;
        let dv_dy = ua.1 * e0y + ub.1 * e1y + uc.1 * e2y;
        let tw_f = tex_w as f32;
        let th_f = tex_h as f32;
        let dut_dx = du_dx * tw_f;
        let dvt_dx = dv_dx * th_f;
        let dut_dy = du_dy * tw_f;
        let dvt_dy = dv_dy * th_f;
        let mut row_ut = (ua.0 * row_w0 + ub.0 * row_w1 + uc.0 * row_w2) * tw_f;
        let mut row_vt = (ua.1 * row_w0 + ub.1 * row_w1 + uc.1 * row_w2) * th_f;

        let shade_q = (shade.clamp(0.0, 1.0) * 256.0) as u32;
        let tw_i = tex_w as i32;
        let th_i = tex_h as i32;
        let width_usize = self.width as usize;
        let pixels_ptr = self.pixels.as_mut_ptr();
        let tex_ptr = tex.as_ptr();

        for y in y_min..=y_max {
            let mut w0 = row_w0;
            let mut w1 = row_w1;
            let mut w2 = row_w2;
            let mut ut = row_ut;
            let mut vt = row_vt;
            let row_base = (y as usize) * width_usize;
            for x in x_min..=x_max {
                if w0 >= -1.0e-9 && w1 >= -1.0e-9 && w2 >= -1.0e-9 {
                    let tx = (ut as i32).clamp(0, tw_i - 1) as usize;
                    let ty = (vt as i32).clamp(0, th_i - 1) as usize;
                    let source = (ty * tw + tx) * 4;
                    // SAFETY: texture length was checked against tw*th*4 and
                    // both indices are clamped into range.
                    unsafe {
                        let src = tex_ptr.add(source);
                        let alpha = *src.add(3);
                        if alpha != 0 {
                            let r = ((*src as u32 * shade_q) >> 8) as u8;
                            let g = ((*src.add(1) as u32 * shade_q) >> 8) as u8;
                            let bl = ((*src.add(2) as u32 * shade_q) >> 8) as u8;
                            let dst = pixels_ptr.add((row_base + x as usize) * 4);
                            if alpha == 255 {
                                *dst = r;
                                *dst.add(1) = g;
                                *dst.add(2) = bl;
                                *dst.add(3) = 255;
                            } else {
                                let sa = alpha as u32;
                                let da = *dst.add(3) as u32;
                                let out_a = sa + (da * (255 - sa)) / 255;
                                if out_a > 0 {
                                    let dw = (da * (255 - sa)) / 255;
                                    *dst = ((r as u32 * sa + *dst as u32 * dw) / out_a) as u8;
                                    *dst.add(1) =
                                        ((g as u32 * sa + *dst.add(1) as u32 * dw) / out_a) as u8;
                                    *dst.add(2) =
                                        ((bl as u32 * sa + *dst.add(2) as u32 * dw) / out_a) as u8;
                                    *dst.add(3) = out_a as u8;
                                }
                            }
                        }
                    }
                }
                w0 += e0x;
                w1 += e1x;
                w2 += e2x;
                ut += dut_dx;
                vt += dvt_dx;
            }
            row_w0 += e0y;
            row_w1 += e1y;
            row_w2 += e2y;
            row_ut += dut_dy;
            row_vt += dvt_dy;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn flat_triangle(
        &mut self,
        a: [f32; 2],
        b: [f32; 2],
        c: [f32; 2],
        shade: f32,
        x_min: i32,
        x_max: i32,
        y_min: i32,
        y_max: i32,
        area: f32,
    ) {
        let inv_area = 1.0 / area;
        let edge_terms = |from: [f32; 2], to: [f32; 2]| -> (f32, f32, f32) {
            let ax = -(to[1] - from[1]) * inv_area;
            let ay = (to[0] - from[0]) * inv_area;
            let cc = ((to[1] - from[1]) * from[0] - (to[0] - from[0]) * from[1]) * inv_area;
            (ax, ay, cc)
        };
        let (e0x, e0y, e0c) = edge_terms(b, c);
        let (e1x, e1y, e1c) = edge_terms(c, a);
        let (e2x, e2y, e2c) = edge_terms(a, b);
        let px0 = x_min as f32 + 0.5;
        let py0 = y_min as f32 + 0.5;
        let mut row_w0 = e0x * px0 + e0y * py0 + e0c;
        let mut row_w1 = e1x * px0 + e1y * py0 + e1c;
        let mut row_w2 = e2x * px0 + e2y * py0 + e2c;
        let level = (150.0 * shade) as u8;
        let width_usize = self.width as usize;
        let pixels_ptr = self.pixels.as_mut_ptr();
        for y in y_min..=y_max {
            let mut w0 = row_w0;
            let mut w1 = row_w1;
            let mut w2 = row_w2;
            let row_base = (y as usize) * width_usize;
            for x in x_min..=x_max {
                if w0 >= -1.0e-9 && w1 >= -1.0e-9 && w2 >= -1.0e-9 {
                    // SAFETY: x/y were clamped to the framebuffer bounds.
                    unsafe {
                        let dst = pixels_ptr.add((row_base + x as usize) * 4);
                        *dst = level;
                        *dst.add(1) = level;
                        *dst.add(2) = level.saturating_add(12);
                        *dst.add(3) = 255;
                    }
                }
                w0 += e0x;
                w1 += e1x;
                w2 += e2x;
            }
            row_w0 += e0y;
            row_w1 += e1y;
            row_w2 += e2y;
        }
    }
}

#[cfg(test)]
mod preparation_tests {
    use super::*;
    fn reference_prepare(
        model: &Model,
        layers: &[render::ActiveLayer],
        pose: &PoseInput,
        physics: &mut PhysicsBank,
        out_w: u32,
        out_h: u32,
        hidden: Option<&[usize]>,
    ) -> Vec<ScreenQuad> {
        if out_w == 0 || out_h == 0 {
            return Vec::new();
        }
        // The same bone matrices as world rendering, so the preview animates.
        let (world, visible, _) = render::bone_matrices(model, layers, pose, physics);
        let blocked = hidden.map(|roots| render::subtree_mask(model, roots));

        struct ViewQuad {
            corners: [[f32; 2]; 4],
            depth: f32,
            uv: [f32; 4],
            shade: f32,
        }
        let yaw = -25.0f32.to_radians();
        let camera = {
            // A quarter turn around the model, then a slight look-down.
            let m = Affine::rotate_y(yaw);
            m.mul(&Affine::rotate_x(-5.0f32.to_radians()))
        };
        let light = normalize(LIGHT);
        let mut quads: Vec<ViewQuad> = Vec::with_capacity(4096);
        for (index, bone) in model.bones.iter().enumerate() {
            if bone.never_render
                || !visible.get(index).copied().unwrap_or(true)
                || blocked
                    .as_ref()
                    .is_some_and(|mask| mask.get(index).copied().unwrap_or(false))
            {
                continue;
            }
            for cube in &bone.cubes {
                let cube_matrix = cube.matrix();
                let matrix = world[index].mul(&cube_matrix);
                for quad in &cube.quads {
                    let mut view = [[0.0f32; 3]; 4];
                    for (corner, source) in view.iter_mut().zip(quad.corners) {
                        let point = matrix.point(source);
                        *corner = camera.point(point);
                    }
                    let a = view[0];
                    let b = view[1];
                    let c = view[2];
                    let d = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
                    let e = [c[0] - a[0], c[1] - a[1], c[2] - a[2]];
                    let n = [
                        d[1] * e[2] - d[2] * e[1],
                        d[2] * e[0] - d[0] * e[2],
                        d[0] * e[1] - d[1] * e[0],
                    ];
                    let length = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
                    let normal_view = if length > 1e-9 {
                        [n[0] / length, n[1] / length, n[2] / length]
                    } else {
                        [0.0, 0.0, 1.0]
                    };
                    let dot = normal_view[0] * light[0]
                        + normal_view[1] * light[1]
                        + normal_view[2] * light[2];
                    let shade = 0.45 + 0.55 * dot.clamp(0.0, 1.0);
                    quads.push(ViewQuad {
                        corners: [
                            [view[0][0], view[0][1]],
                            [view[1][0], view[1][1]],
                            [view[2][0], view[2][1]],
                            [view[3][0], view[3][1]],
                        ],
                        depth: (a[2] + b[2] + c[2] + view[3][2]) * 0.25,
                        uv: quad.uv,
                        shade,
                    });
                }
            }
        }
        // Fit: the projected bounds set the scale, centred in the output.
        let (mut x_min, mut x_max) = (f32::INFINITY, f32::NEG_INFINITY);
        let (mut y_min, mut y_max) = (f32::INFINITY, f32::NEG_INFINITY);
        for quad in &quads {
            for corner in &quad.corners {
                x_min = x_min.min(corner[0]);
                x_max = x_max.max(corner[0]);
                y_min = y_min.min(corner[1]);
                y_max = y_max.max(corner[1]);
            }
        }
        if !x_min.is_finite() {
            return Vec::new();
        }
        let (x_span, y_span) = ((x_max - x_min).max(1e-4), (y_max - y_min).max(1e-4));
        let scale = ((out_w as f32 * 0.86) / x_span).min((out_h as f32 * 0.86) / y_span);
        let centre_x = out_w as f32 / 2.0 - (x_min + x_max) / 2.0 * scale;
        let centre_y = out_h as f32 / 2.0 + (y_min + y_max) / 2.0 * scale;
        let project = |corner: [f32; 2]| -> [f32; 2] {
            [centre_x + corner[0] * scale, centre_y - corner[1] * scale]
        };

        // Painter's order: farthest first.
        quads.sort_by(|a, b| {
            b.depth
                .partial_cmp(&a.depth)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        let w_f = out_w as f32;
        let h_f = out_h as f32;
        let screen_quads = quads
            .into_iter()
            .map(|quad| {
                let corners = [
                    project(quad.corners[0]),
                    project(quad.corners[1]),
                    project(quad.corners[2]),
                    project(quad.corners[3]),
                ];
                let mut bx0 = f32::INFINITY;
                let mut bx1 = f32::NEG_INFINITY;
                let mut by0 = f32::INFINITY;
                let mut by1 = f32::NEG_INFINITY;
                for corner in &corners {
                    bx0 = bx0.min(corner[0]);
                    bx1 = bx1.max(corner[0]);
                    by0 = by0.min(corner[1]);
                    by1 = by1.max(corner[1]);
                }
                bx0 = bx0.max(0.0).floor();
                bx1 = bx1.min(w_f - 1.0).ceil();
                by0 = by0.max(0.0).floor();
                by1 = by1.min(h_f - 1.0).ceil();
                let area = if bx1 >= bx0 && by1 >= by0 {
                    ((bx1 - bx0 + 1.0) * (by1 - by0 + 1.0)) as u32
                } else {
                    0
                };
                ScreenQuad {
                    corners,
                    uv: quad.uv,
                    shade: quad.shade,
                    cost: area.max(8),
                }
            })
            .collect();
        screen_quads
    }

    fn reference_pixels(
        model: &Model,
        pose: &PoseInput,
        rgba: Option<(&[u8], u32, u32)>,
        w: u32,
        h: u32,
        hidden: Option<&[usize]>,
    ) -> (Vec<u8>, u128, u128) {
        let total = std::time::Instant::now();
        let quads = reference_prepare(model, &[], pose, &mut PhysicsBank::default(), w, h, hidden);
        let mut pixels = vec![0; w as usize * h as usize * 4];
        let mut frame = Frame {
            width: w,
            height: h,
            pixels: &mut pixels,
            texture: rgba,
        };
        let mut start = total;
        let mut spent = 0u32;
        let mut peak = 0;
        for q in &quads {
            if spent > 0 && spent.saturating_add(q.cost) > 100_000 {
                peak = peak.max(start.elapsed().as_micros());
                start = std::time::Instant::now();
                spent = 0;
            }
            let uv = [
                (q.uv[2], q.uv[1]),
                (q.uv[0], q.uv[1]),
                (q.uv[0], q.uv[3]),
                (q.uv[2], q.uv[3]),
            ];
            frame.quad(&q.corners, &uv, q.shade);
            spent = spent.saturating_add(q.cost.max(1));
        }
        peak = peak.max(start.elapsed().as_micros());
        (pixels, peak, total.elapsed().as_micros())
    }

    fn check_model(
        model: &Model,
        w: u32,
        h: u32,
        hidden: Option<&[usize]>,
    ) -> (usize, u128, u128, u128, u128) {
        let texture: Vec<u8> = (0..32 * 32)
            .flat_map(|i| {
                [
                    (i * 47) as u8,
                    (i * 17) as u8,
                    (i * 97) as u8,
                    [0, 127, 255][i % 3],
                ]
            })
            .collect();
        let rgba = Some((texture.as_slice(), 32, 32));
        let pose = PoseInput {
            age: 12.,
            ..Default::default()
        };
        let (expected, old, old_total) = reference_pixels(model, &pose, rgba, w, h, hidden);
        let start = std::time::Instant::now();
        let mut job = prepare(model, &[], &pose, &mut PhysicsBank::default(), w, h, hidden);
        let total = start;
        let mut worst = 0;
        let mut steps = 0;
        loop {
            let start = if steps == 0 {
                total
            } else {
                std::time::Instant::now()
            };
            let done = job.step(model, rgba, 100_000);
            worst = worst.max(start.elapsed().as_micros());
            steps += 1;
            assert!(steps < 10_000);
            if done {
                break;
            }
        }
        assert_eq!(job.into_pixels(), expected, "exact pixels");
        (steps, old, worst, old_total, total.elapsed().as_micros())
    }

    #[test]
    fn incremental_preview_keeps_depth_ties_and_translucency() {
        let mut model=crate::geo::parse(r#"{"minecraft:geometry":[{"description":{"identifier":"geometry.test","texture_width":32,"texture_height":32},"bones":[{"name":"root","pivot":[0,0,0],"cubes":[{"origin":[-4,0,-4],"size":[8,8,8],"uv":[0,0]}]}]}]}"#).unwrap();
        let cube = model.bones[0].cubes[0].clone();
        model.bones[0].cubes.extend(std::iter::repeat_n(cube, 449));
        let (steps, _, _, _, _) = check_model(&model, 96, 112, None);
        assert!(steps > 3);
        check_model(&model, 64, 64, Some(&[0]));
        check_model(&model, 0, 64, None);
    }

    #[test]
    #[ignore = "optional local authorized fixtures"]
    fn preview_fixture_pixel_equivalence() {
        fn scan(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if entry.file_type().unwrap().is_dir() {
                    scan(&path, out)
                } else if path.file_name().is_some_and(|x| x == "main.json") {
                    out.push(path)
                }
            }
        }
        let root = std::env::var_os("YSM_SAMPLE_MODEL_ROOT").expect("set fixture directory");
        let mut files = Vec::new();
        scan(std::path::Path::new(&root), &mut files);
        assert!(!files.is_empty());
        let mut old_max = 0;
        let mut new_max = 0;
        for path in &files {
            let text = std::fs::read_to_string(path).unwrap();
            let model = crate::geo::parse(text.trim_start_matches('\u{feff}')).unwrap();
            let (steps, old, worst, ot, nt) = check_model(&model, 176, 256, None);
            let (_ps, po, pn, pt0, pt1) = check_model(&model, 384, 480, None);
            println!("full preview peak {po}/{pn}us total {pt0}/{pt1}us");
            old_max = old_max.max(old);
            new_max = new_max.max(worst);
            println!(
                "{}: {steps} steps, original peak {old}us, new peak {worst}us, totals {ot}/{nt}us",
                path.parent()
                    .unwrap()
                    .parent()
                    .unwrap()
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
            );
        }
        println!(
            "{} actual rigs exact RGBA; original worst step {old_max}us, new worst step {new_max}us",
            files.len()
        );
    }
}
