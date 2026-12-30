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
//! Rasterisation is split into small per-tick steps (`RasterJob`) so a large
//! model (hundreds of bones, tens of thousands of quads) never stalls a client
//! tick while the menu is open: one tick spends a bounded number of pixels and
//! the next tick continues where the previous one stopped.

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

/// A prepared preview frame whose quads are rasterised incrementally by
/// `step`.
pub struct RasterJob {
    width: u32,
    height: u32,
    quads: Vec<ScreenQuad>,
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

    /// Rasterises quads until roughly `budget` pixels of bounding-box work
    /// have been spent (or every quad is done), returning true when finished.
    pub fn step(&mut self, texture: Option<(&[u8], u32, u32)>, budget: u32) -> bool {
        if self.pixels.len() < (self.width as usize) * (self.height as usize) * 4 {
            self.pixels
                .resize((self.width as usize) * (self.height as usize) * 4, 0);
        }
        let mut spent = 0u32;
        while self.next < self.quads.len() {
            let quad = self.quads[self.next];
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
            self.next += 1;
        }
        self.next >= self.quads.len()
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
    let _ = job.step(rgba, u32::MAX);
    job.into_pixels()
}

/// Builds the projected, depth-sorted quad list for one preview frame. The
/// skeletal/Molang evaluation and geometry gather happen here once; the
/// returned `RasterJob` can then be advanced a little at a time.
pub fn prepare(
    model: &Model,
    layers: &[render::ActiveLayer],
    pose: &PoseInput,
    physics: &mut PhysicsBank,
    out_w: u32,
    out_h: u32,
    hidden: Option<&[usize]>,
) -> RasterJob {
    let pixel_bytes = (out_w as usize) * (out_h as usize) * 4;
    let empty = |quads: Vec<ScreenQuad>| RasterJob {
        width: out_w,
        height: out_h,
        quads,
        next: 0,
        pixels: vec![0u8; pixel_bytes],
    };
    if out_w == 0 || out_h == 0 {
        return empty(Vec::new());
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
            let pivot = cube.pivot;
            let cube_matrix = Affine::translate(pivot[0], pivot[1], pivot[2])
                .mul(&Affine::rotate_z(cube.rotation[2]))
                .mul(&Affine::rotate_y(cube.rotation[1]))
                .mul(&Affine::rotate_x(cube.rotation[0]))
                .mul(&Affine::translate(-pivot[0], -pivot[1], -pivot[2]));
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
        return empty(Vec::new());
    }
    let (x_span, y_span) = ((x_max - x_min).max(1e-4), (y_max - y_min).max(1e-4));
    let scale = ((out_w as f32 * 0.86) / x_span).min((out_h as f32 * 0.86) / y_span);
    let centre_x = out_w as f32 / 2.0 - (x_min + x_max) / 2.0 * scale;
    let centre_y = out_h as f32 / 2.0 + (y_min + y_max) / 2.0 * scale;
    let project = |corner: [f32; 2]| -> [f32; 2] {
        [
            centre_x + corner[0] * scale,
            centre_y - corner[1] * scale,
        ]
    };

    // Painter's order: farthest first.
    quads.sort_by(|a, b| b.depth.partial_cmp(&a.depth).unwrap_or(std::cmp::Ordering::Equal));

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
    empty(screen_quads)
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

