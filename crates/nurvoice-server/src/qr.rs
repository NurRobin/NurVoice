//! A pairing ticket as a QR picture, for `nurvoice-server tester add --qr`.

use anyhow::{Context, Result};
use qrcodegen::{QrCode, QrCodeEcc};

/// Light modules around the symbol, as the standard asks for.
const QUIET: i32 = 4;
/// Pixels per module: large enough to scan from a screen or a print.
const SCALE: usize = 8;

/// `text` as a QR code in a PNG (8-bit grey, dark on white).
pub fn png(text: &str) -> Result<Vec<u8>> {
    let qr = QrCode::encode_text(text, QrCodeEcc::Medium)
        .map_err(|e| anyhow::anyhow!("the ticket does not fit a QR code: {e}"))?;
    let modules = (qr.size() + 2 * QUIET) as usize;
    let side = modules * SCALE;
    let mut pixels = vec![0xffu8; side * side];
    for my in 0..modules {
        for mx in 0..modules {
            // get_module is false (light) outside the symbol
            if !qr.get_module(mx as i32 - QUIET, my as i32 - QUIET) {
                continue;
            }
            for y in my * SCALE..(my + 1) * SCALE {
                pixels[y * side + mx * SCALE..y * side + (mx + 1) * SCALE].fill(0);
            }
        }
    }
    let mut out = Vec::new();
    let mut enc = png::Encoder::new(&mut out, side as u32, side as u32);
    enc.set_color(png::ColorType::Grayscale);
    enc.set_depth(png::BitDepth::Eight);
    let mut w = enc.write_header().context("writing the QR picture")?;
    w.write_image_data(&pixels)
        .context("writing the QR picture")?;
    w.finish().context("writing the QR picture")?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_picture_shows_the_code_of_the_text() {
        let text = "NURVOICE://PAIR/NV1ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
        let bytes = png(text).unwrap();
        let mut reader = png::Decoder::new(std::io::Cursor::new(&bytes))
            .read_info()
            .unwrap();
        let mut buf = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut buf).unwrap();
        let qr = QrCode::encode_text(text, QrCodeEcc::Medium).unwrap();
        let side = ((qr.size() + 2 * QUIET) as usize) * SCALE;
        assert_eq!((info.width as usize, info.height as usize), (side, side));
        assert_eq!(info.color_type, png::ColorType::Grayscale);
        // the middle of every module, quiet zone included
        for my in -QUIET..qr.size() + QUIET {
            for mx in -QUIET..qr.size() + QUIET {
                let x = (mx + QUIET) as usize * SCALE + SCALE / 2;
                let y = (my + QUIET) as usize * SCALE + SCALE / 2;
                let dark = buf[y * side + x] == 0;
                assert_eq!(dark, qr.get_module(mx, my), "module {mx},{my}");
            }
        }
    }
}
