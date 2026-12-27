//! Pure-Rust AVIF decoding.
//!
//! ISOBMFF/HEIF container parsing is handled by `avif-parse`, the AV1 bitstream
//! is decoded by `rav1d-safe` (the safe Rust port of dav1d), and the YUV to
//! RGBA conversion, chroma upsampling and alpha composition are implemented
//! here. No C library, FFI or assembler is involved, so it builds for
//! `wasm32-unknown-unknown`.

use avif_parse::AvifData;
use rav1d_safe::src::managed::{
    ColorRange, CpuLevel, Decoder, Frame, MatrixCoefficients, PixelLayout, Planes, PlaneView16,
    PlaneView8, Settings,
};

fn settings() -> Settings {
    let mut settings = Settings::default();
    settings.threads = 1;
    settings.frame_size_limit = 4096 * 4096;
    // Scalar path: identical on wasm32 and host, avoids rav1d-safe's aarch64
    // NEON loop-restoration bounds bug on Apple Silicon.
    settings.cpu_level = CpuLevel::Scalar;
    settings
}

fn decode_obu(obu: &[u8]) -> Result<Frame, String> {
    let mut decoder = Decoder::with_settings(settings())
        .map_err(|e| format!("avif: AV1 decoder init failed: {e:?}"))?;
    match decoder.decode(obu) {
        Ok(Some(frame)) => Ok(frame),
        Ok(None) => decoder
            .flush()
            .map_err(|e| format!("avif: AV1 flush failed: {e:?}"))?
            .into_iter()
            .next()
            .ok_or_else(|| "avif: no AV1 frame decoded".to_owned()),
        Err(e) => Err(format!("avif: AV1 decode failed: {e:?}")),
    }
}

/// Decodes an AVIF image to RGBA8 pixels, row by row from the top left.
pub fn decode_avif(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    let mut cursor = std::io::Cursor::new(bytes);
    let avif = AvifData::from_reader(&mut cursor).map_err(|e| format!("avif container: {e:?}"))?;
    let color = decode_obu(&avif.primary_item)?;
    let (width, height) = (color.width(), color.height());
    if width == 0 || height == 0 || (width as usize) * (height as usize) > 4096 * 4096 {
        return Err("avif: invalid frame size".into());
    }
    let info = color.color_info();
    let full = info.color_range == ColorRange::Full;
    let matrix = info.matrix_coefficients;
    let mut rgba = frame_to_rgba(&color, full, matrix)?;

    if let Some(alpha_obu) = avif.alpha_item.as_deref() {
        let alpha_frame = decode_obu(alpha_obu)?;
        let alpha_full = alpha_frame.color_info().color_range == ColorRange::Full;
        apply_alpha(&mut rgba, width, height, &alpha_frame, alpha_full)?;
        if avif.premultiplied_alpha {
            unpremultiply(&mut rgba);
        }
    }
    Ok((width, height, rgba))
}

fn clamp8(value: f32) -> u8 {
    value.round().clamp(0.0, 255.0) as u8
}

fn yuv_to_rgb(y: f32, u: f32, v: f32, matrix: MatrixCoefficients, full: bool) -> [u8; 3] {
    let (kr, kb) = match matrix {
        MatrixCoefficients::BT709 => (0.2126, 0.0722),
        MatrixCoefficients::BT2020NCL | MatrixCoefficients::BT2020CL => (0.2627, 0.0593),
        MatrixCoefficients::FCC => (0.30, 0.11),
        _ => (0.299, 0.114),
    };
    let kg = 1.0 - kr - kb;
    let (y, u, v) = if full {
        (y, u - 128.0, v - 128.0)
    } else {
        (
            (y - 16.0) * 255.0 / 219.0,
            (u - 128.0) * 255.0 / 224.0,
            (v - 128.0) * 255.0 / 224.0,
        )
    };
    let r = y + 2.0 * (1.0 - kr) * v;
    let b = y + 2.0 * (1.0 - kb) * u;
    let g = y - (2.0 * kr * (1.0 - kr) / kg) * v - (2.0 * kb * (1.0 - kb) / kg) * u;
    [clamp8(r), clamp8(g), clamp8(b)]
}

fn frame_to_rgba(
    frame: &Frame,
    full: bool,
    matrix: MatrixCoefficients,
) -> Result<Vec<u8>, String> {
    let width = frame.width() as usize;
    let height = frame.height() as usize;
    let layout = frame.pixel_layout();
    let shift = frame.bit_depth().saturating_sub(8);
    let scale = if shift == 0 { 1.0 } else { (1u32 << shift) as f32 };
    let mut rgba = vec![0u8; width * height * 4];

    match frame.planes() {
        Planes::Depth8(planes) => {
            let y = planes.y();
            let u = planes.u();
            let v = planes.v();
            for py in 0..height {
                let y_row = y.row(py);
                let cy = chroma_coords(py, layout);
                let u_row = u.as_ref().map(|p| p.row(cy.min(p.height().saturating_sub(1))));
                let v_row = v.as_ref().map(|p| p.row(cy.min(p.height().saturating_sub(1))));
                for px in 0..width {
                    let cx = match layout {
                        PixelLayout::I420 | PixelLayout::I422 => px / 2,
                        _ => px,
                    };
                    let uu = u_row
                        .and_then(|row| row.get(cx.min(row.len().saturating_sub(1))))
                        .copied()
                        .unwrap_or(128) as f32;
                    let vv = v_row
                        .and_then(|row| row.get(cx.min(row.len().saturating_sub(1))))
                        .copied()
                        .unwrap_or(128) as f32;
                    let [r, g, b] = yuv_to_rgb(y_row[px] as f32, uu, vv, matrix, full);
                    let at = (py * width + px) * 4;
                    rgba[at..at + 4].copy_from_slice(&[r, g, b, 255]);
                }
            }
        }
        Planes::Depth16(planes) => {
            fill_depth16(&planes.y(), planes.u().as_ref(), planes.v().as_ref(), layout, width, height, scale, full, matrix, &mut rgba);
        }
    }
    Ok(rgba)
}

#[allow(clippy::too_many_arguments)]
fn fill_depth16(
    y: &PlaneView16<'_>,
    u: Option<&PlaneView16<'_>>,
    v: Option<&PlaneView16<'_>>,
    layout: PixelLayout,
    width: usize,
    height: usize,
    scale: f32,
    full: bool,
    matrix: MatrixCoefficients,
    rgba: &mut [u8],
) {
    for py in 0..height {
        let y_row = y.row(py);
        let cy = chroma_coords(py, layout);
        let u_row = u.map(|p| p.row(cy.min(p.height().saturating_sub(1))));
        let v_row = v.map(|p| p.row(cy.min(p.height().saturating_sub(1))));
        for px in 0..width {
            let cx = match layout {
                PixelLayout::I420 | PixelLayout::I422 => px / 2,
                _ => px,
            };
            let uu = u_row
                .and_then(|row| row.get(cx.min(row.len().saturating_sub(1))))
                .copied()
                .unwrap_or((128.0 * scale) as u16) as f32
                / scale;
            let vv = v_row
                .and_then(|row| row.get(cx.min(row.len().saturating_sub(1))))
                .copied()
                .unwrap_or((128.0 * scale) as u16) as f32
                / scale;
            let [r, g, b] = yuv_to_rgb(y_row[px] as f32 / scale, uu, vv, matrix, full);
            let at = (py * width + px) * 4;
            rgba[at..at + 4].copy_from_slice(&[r, g, b, 255]);
        }
    }
}

fn chroma_coords(py: usize, layout: PixelLayout) -> usize {
    match layout {
        PixelLayout::I420 | PixelLayout::I422 => py / 2,
        _ => py,
    }
}

fn apply_alpha(
    rgba: &mut [u8],
    width: u32,
    height: u32,
    frame: &Frame,
    full: bool,
) -> Result<(), String> {
    let (w, h) = (width as usize, height as usize);
    if frame.width() as usize != w || frame.height() as usize != h {
        return Err("avif: alpha plane size differs from color".into());
    }
    let shift = frame.bit_depth().saturating_sub(8);
    let scale = if shift == 0 { 1.0 } else { (1u32 << shift) as f32 };
    match frame.planes() {
        Planes::Depth8(planes) => {
            let y = planes.y();
            for py in 0..h {
                let row = y.row(py);
                for px in 0..w {
                    let a = row[px] as f32;
                    let a = if full { a } else { (a - 16.0) * 255.0 / 219.0 };
                    rgba[(py * w + px) * 4 + 3] = clamp8(a);
                }
            }
        }
        Planes::Depth16(planes) => {
            let y = planes.y();
            for py in 0..h {
                let row = y.row(py);
                for px in 0..w {
                    let a = row[px] as f32 / scale;
                    let a = if full { a } else { (a - 16.0) * 255.0 / 219.0 };
                    rgba[(py * w + px) * 4 + 3] = clamp8(a);
                }
            }
        }
    }
    Ok(())
}

fn unpremultiply(rgba: &mut [u8]) {
    for pixel in rgba.chunks_exact_mut(4) {
        let a = pixel[3] as f32 / 255.0;
        if a <= 0.0 {
            pixel[0] = 0;
            pixel[1] = 0;
            pixel[2] = 0;
        } else if a < 1.0 {
            for channel in &mut pixel[..3] {
                *channel = clamp8(*channel as f32 / a);
            }
        }
    }
}
