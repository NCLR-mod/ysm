//! The model picker's and top-left HUD's animated preview: a software render
//! of the selected model into the GUI atlas through a dynamic texture.
//!
//! The mod draws the preview itself because `GuiEntityView` renders the local
//! player entity — the vanilla skin — and the world-side `render_player_pre`
//! hook never fires for screen previews. Every tick while the menu is open the
//! current animation's bone matrices are rasterised (orthographic front-quarter
//! view, painter-sorted textured quads, one Lambert term) so the preview moves.

use crate::geo::Model;
use crate::math::Affine;
use crate::physics::PhysicsBank;
use crate::render::{self, PoseInput};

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
    // The same bone matrices as world rendering, so the preview animates.
    let (world, visible, _) = render::bone_matrices(model, layers, pose, physics);
    let blocked = hidden.map(|roots| render::subtree_mask(model, roots));

    // Gather the view-space quads: (corner xy in view units, view z, uv rect).
    struct ViewQuad {
        corners: [[f32; 2]; 4],
        depth: f32,
        uv: [f32; 4],
        normal_view: [f32; 3],
    }
    let yaw = -25.0f32.to_radians();
    let camera = {
        // A quarter turn around the model, then a slight look-down.
        let m = Affine::rotate_y(yaw);
        m.mul(&Affine::rotate_x(-5.0f32.to_radians()))
    };
    let mut quads: Vec<ViewQuad> = Vec::with_capacity(4096);
    for (index, bone) in model.bones.iter().enumerate() {
        if bone.never_render
            || !visible.get(index).copied().unwrap_or(true)
            || blocked.as_ref().is_some_and(|mask| mask.get(index).copied().unwrap_or(false))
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
                // Keep everything on the stack: this loop runs tens of
                // thousands of times per preview frame.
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
                quads.push(ViewQuad {
                    corners: [
                        [view[0][0], view[0][1]],
                        [view[1][0], view[1][1]],
                        [view[2][0], view[2][1]],
                        [view[3][0], view[3][1]],
                    ],
                    depth: (a[2] + b[2] + c[2] + view[3][2]) * 0.25,
                    uv: quad.uv,
                    normal_view,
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
        return vec![0; (out_w * out_h * 4) as usize];
    }
    let (x_span, y_span) = ((x_max - x_min).max(1e-4), (y_max - y_min).max(1e-4));
    let scale = ((out_w as f32 * 0.86) / x_span).min((out_h as f32 * 0.86) / y_span);
    let centre_x = out_w as f32 / 2.0 - (x_min + x_max) / 2.0 * scale;
    let centre_y = out_h as f32 / 2.0 + (y_min + y_max) / 2.0 * scale;
    let project = |corner: [f32; 2]| -> (f32, f32) {
        (centre_x + corner[0] * scale, centre_y - corner[1] * scale)
    };

    // Painter's order: farthest first.
    quads.sort_by(|a, b| b.depth.partial_cmp(&a.depth).unwrap_or(std::cmp::Ordering::Equal));

    let mut out = vec![0u8; (out_w * out_h * 4) as usize];
    let light = normalize([-0.3, 0.8, 0.6]);
    let mut frame = Frame {
        width: out_w,
        height: out_h,
        pixels: &mut out,
        texture: rgba,
    };
    for quad in &quads {
        // Lambert: the view-space normal against a fixed light, clamped so
        // back faces keep a visible floor.
        let shade = {
            let dot = quad.normal_view[0] * light[0]
                + quad.normal_view[1] * light[1]
                + quad.normal_view[2] * light[2];
            0.45 + 0.55 * dot.clamp(0.0, 1.0)
        };
        // Corner UVs for [TR, TL, BL, BR]: the rect's four corners.
        let corner_uvs = [
            (quad.uv[2], quad.uv[1]),
            (quad.uv[0], quad.uv[1]),
            (quad.uv[0], quad.uv[3]),
            (quad.uv[2], quad.uv[3]),
        ];
        let screen: [(f32, f32); 4] = [
            project(quad.corners[0]),
            project(quad.corners[1]),
            project(quad.corners[2]),
            project(quad.corners[3]),
        ];
        frame.quad(&screen, &corner_uvs, shade);
    }
    out
}

fn normalize(vector: [f32; 3]) -> [f32; 3] {
    let length = (vector[0] * vector[0] + vector[1] * vector[1] + vector[2] * vector[2]).sqrt();
    if length > 1e-9 {
        [vector[0] / length, vector[1] / length, vector[2] / length]
    } else {
        [0.0, 1.0, 0.0]
    }
}

/// A tiny RGBA8 framebuffer with a nearest-sampled affine quad rasterizer.
struct Frame<'a> {
    width: u32,
    height: u32,
    pixels: &'a mut [u8],
    texture: Option<(&'a [u8], u32, u32)>,
}

impl<'a> Frame<'a> {
    /// Rasterizes one quad as two triangles, splitting along the longest
    /// diagonal, sampling the texture nearest at the affine-mapped UV.
    fn quad(&mut self, screen: &[(f32, f32); 4], corner_uvs: &[(f32, f32); 4], shade: f32) {
        // Split [TR, TL, BL, BR] along TR-BL: (0,1,2) and (0,2,3).
        self.triangle(screen[0], screen[1], screen[2], corner_uvs[0], corner_uvs[1], corner_uvs[2], shade);
        self.triangle(screen[0], screen[2], screen[3], corner_uvs[0], corner_uvs[2], corner_uvs[3], shade);
    }

    #[allow(clippy::too_many_arguments)]
    fn triangle(
        &mut self,
        a: (f32, f32),
        b: (f32, f32),
        c: (f32, f32),
        ua: (f32, f32),
        ub: (f32, f32),
        uc: (f32, f32),
        shade: f32,
    ) {
        let x_min = a.0.min(b.0).min(c.0).floor().max(0.0) as i32;
        let x_max = a.0.max(b.0).max(c.0).ceil().min(self.width as f32 - 1.0) as i32;
        let y_min = a.1.min(b.1).min(c.1).floor().max(0.0) as i32;
        let y_max = a.1.max(b.1).max(c.1).ceil().min(self.height as f32 - 1.0) as i32;
        if x_min > x_max || y_min > y_max {
            return;
        }
        let edge = |px: f32, py: f32, from: (f32, f32), to: (f32, f32)| {
            (to.0 - from.0) * (py - from.1) - (to.1 - from.1) * (px - from.0)
        };
        let area = edge(c.0, c.1, a, b);
        if area.abs() < 1e-9 {
            return;
        }
        let (tex, tex_w, tex_h) = match self.texture {
            Some((tex, w, h)) if w > 0 && h > 0 => (tex, w, h),
            _ => {
                // No texture: flat warm gray, still shaded.
                self.flat_triangle(a, b, c, shade);
                return;
            }
        };
        let inv_area = 1.0 / area;
        let edge_terms = |from: (f32, f32), to: (f32, f32)| {
            let ax = -(to.1 - from.1) * inv_area;
            let ay = (to.0 - from.0) * inv_area;
            let c = ((to.1 - from.1) * from.0 - (to.0 - from.0) * from.1) * inv_area;
            (ax, ay, c)
        };
        let (e0x, e0y, e0c) = edge_terms(b, c);
        let (e1x, e1y, e1c) = edge_terms(c, a);
        let (e2x, e2y, e2c) = edge_terms(a, b);
        let shade_u8 = (255.0 * shade).min(255.0) as u32;
        for y in y_min..=y_max {
            let py = y as f32 + 0.5;
            for x in x_min..=x_max {
                let px = x as f32 + 0.5;
                let w0 = e0x * px + e0y * py + e0c;
                let w1 = e1x * px + e1y * py + e1c;
                let w2 = e2x * px + e2y * py + e2c;
                if w0 < -1e-9 || w1 < -1e-9 || w2 < -1e-9 {
                    continue;
                }
                let u = ua.0 * w0 + ub.0 * w1 + uc.0 * w2;
                let v = ua.1 * w0 + ub.1 * w1 + uc.1 * w2;
                let (tx, ty) = (
                    (u * tex_w as f32).floor().clamp(0.0, tex_w as f32 - 1.0) as u32,
                    (v * tex_h as f32).floor().clamp(0.0, tex_h as f32 - 1.0) as u32,
                );
                let source = ((ty * tex_w + tx) * 4) as usize;
                if source + 4 > tex.len() {
                    continue;
                }
                let write = ((y as u32 * self.width + x as u32) * 4) as usize;
                let pixel = &mut self.pixels[write..write + 4];
                pixel[0] = ((tex[source] as u32 * shade_u8) / 255) as u8;
                pixel[1] = ((tex[source + 1] as u32 * shade_u8) / 255) as u8;
                pixel[2] = ((tex[source + 2] as u32 * shade_u8) / 255) as u8;
                pixel[3] = 255;
            }
        }
    }

    fn flat_triangle(&mut self, a: (f32, f32), b: (f32, f32), c: (f32, f32), shade: f32) {
        let x_min = a.0.min(b.0).min(c.0).floor().max(0.0) as i32;
        let x_max = a.0.max(b.0).max(c.0).ceil().min(self.width as f32 - 1.0) as i32;
        let y_min = a.1.min(b.1).min(c.1).floor().max(0.0) as i32;
        let y_max = a.1.max(b.1).max(c.1).ceil().min(self.height as f32 - 1.0) as i32;
        if x_min > x_max || y_min > y_max {
            return;
        }
        let edge = |px: f32, py: f32, from: (f32, f32), to: (f32, f32)| {
            (to.0 - from.0) * (py - from.1) - (to.1 - from.1) * (px - from.0)
        };
        let area = edge(c.0, c.1, a, b);
        if area.abs() < 1e-9 {
            return;
        }
        let level = (150.0 * shade) as u8;
        for y in y_min..=y_max {
            for x in x_min..=x_max {
                let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
                let (w0, w1, w2) = (
                    edge(px, py, b, c) / area,
                    edge(px, py, c, a) / area,
                    edge(px, py, a, b) / area,
                );
                if w0 < -1e-9 || w1 < -1e-9 || w2 < -1e-9 {
                    continue;
                }
                let write = ((y as u32 * self.width + x as u32) * 4) as usize;
                let pixel = &mut self.pixels[write..write + 4];
                pixel[0] = level;
                pixel[1] = level;
                pixel[2] = level + 12;
                pixel[3] = 255;
            }
        }
    }
}
