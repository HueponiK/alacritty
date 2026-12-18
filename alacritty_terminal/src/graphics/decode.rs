//! Decode a complete direct transmission after base64 and chunk processing.

use flate2::{Decompress, FlushDecompress, Status};
use png::{ColorType, Decoder, Transformations};

use super::{Command, MAX_BYTES, Palette, Pixels, Result, TOO_LARGE};

const INVALID_PNG: &str = "EINVAL:invalid PNG image";
const INVALID_ZLIB: &str = "EINVAL:invalid compressed image data";

pub(crate) fn decode(cmd: &Command, mut data: Vec<u8>, limit: usize) -> Result<Pixels> {
    let limit = limit.min(MAX_BYTES);
    let compressed = match cmd.get(b'o') as u8 {
        0 => false,
        b'z' => true,
        _ => return Err("ENOTSUP:unsupported compression"),
    };

    let channels = match cmd.get(b'f') {
        100 => {
            if compressed {
                let size = cmd.get(b'S') as usize;
                if size == 0 {
                    return Err("EINVAL:compressed PNG requires its uncompressed size");
                }
                if size > limit {
                    return Err(TOO_LARGE);
                }
                data = inflate(&data, size)?;
            }
            return decode_png(&data, limit);
        },
        8 | 16 if cmd.action() == b'f' => return Err("EINVAL:indexed images cannot be animated"),
        8 => 1,
        16 => 2,
        24 => 3,
        0 | 32 => 4,
        _ => return Err("ENOTSUP:unsupported pixel format"),
    };

    let width = cmd.get(b's');
    let height = cmd.get(b'v');
    let count = pixel_count(width, height, limit)?;
    let size = count * channels;
    if compressed {
        data = inflate(&data, size)?;
    } else if data.len() != size {
        return Err("EINVAL:pixel data does not match image dimensions");
    }

    // Keep indices intact until display time so palette changes can recolor the image.
    if channels == 3 {
        data.reserve_exact(count);
        data.resize(count * 4, 0);
        expand_in_place::<3>(&mut data, |[r, g, b]| [r, g, b, 255]);
    }
    // Chunk assembly grows geometrically. Don't keep spare transfer capacity in scrollback.
    data.shrink_to_fit();
    Ok(Pixels { width, height, rgba: data })
}

/// Bound the final RGBA texture even for packed PNGs and terminal palette indices.
fn pixel_count(width: u32, height: u32, limit: usize) -> Result<usize> {
    let count = u64::from(width) * u64::from(height);
    if count == 0 {
        return Err("EINVAL:missing image dimensions");
    }
    if count > (limit / 4) as u64 {
        return Err(TOO_LARGE);
    }
    Ok(count as usize)
}

fn inflate(data: &[u8], size: usize) -> Result<Vec<u8>> {
    // A single fixed-capacity decode bounds inflation and requires the zlib trailer even
    // when a truncated stream happens to contain all the expected pixels.
    let mut output = Vec::with_capacity(size);
    let mut decoder = Decompress::new(true);
    let status = decoder
        .decompress_vec(data, &mut output, FlushDecompress::Finish)
        .map_err(|_| INVALID_ZLIB)?;
    if status != Status::StreamEnd
        || decoder.total_in() != data.len() as u64
        || output.len() != size
    {
        return Err(INVALID_ZLIB);
    }
    Ok(output)
}

fn decode_png(data: &[u8], limit: usize) -> Result<Pixels> {
    let mut decoder = Decoder::new(data);
    decoder.set_ignore_text_chunk(true);
    decoder.set_ignore_iccp_chunk(true);
    decoder.ignore_checksums(false);
    // ALPHA expands palettes, transparency keys and sub-byte grayscale to RGBA or gray+alpha.
    decoder.set_transformations(Transformations::ALPHA | Transformations::STRIP_16);
    let (width, height) = decoder.read_header_info().map_err(|_| INVALID_PNG)?.size();
    let count = pixel_count(width, height, limit)?;
    let mut reader = decoder.read_info().map_err(|_| INVALID_PNG)?;
    let mut rgba = vec![0; count * 4];
    let frame = reader.next_frame(&mut rgba).map_err(|_| INVALID_PNG)?;
    if frame.width != width || frame.height != height {
        return Err(INVALID_PNG);
    }
    reader.finish().map_err(|_| INVALID_PNG)?;
    if frame.color_type == ColorType::GrayscaleAlpha {
        expand_in_place::<2>(&mut rgba, |[gray, alpha]| [gray, gray, gray, alpha]);
    }
    Ok(Pixels { width, height, rgba })
}

/// Work backwards so the wider pixels never overwrite unread input.
fn expand_in_place<const N: usize>(rgba: &mut [u8], convert: impl Fn([u8; N]) -> [u8; 4]) {
    for i in (0..rgba.len() / 4).rev() {
        let pixel = *rgba[i * N..].first_chunk::<N>().unwrap();
        rgba[i * 4..][..4].copy_from_slice(&convert(pixel));
    }
}

/// Resolve an indexed image using the terminal's current palette, retaining straight alpha.
pub(super) fn expand(pixels: &Pixels, palette: &Palette) -> Pixels {
    let count = pixels.width as usize * pixels.height as usize;
    let mut rgba = Vec::with_capacity(count * 4);
    let stride = if pixels.rgba.len() == count { 1 } else { 2 };
    for pixel in pixels.rgba.chunks_exact(stride) {
        let [r, g, b] = palette[pixel[0] as usize];
        let alpha = pixel.get(1).copied().unwrap_or(255);
        rgba.extend_from_slice(&[r, g, b, alpha]);
    }
    Pixels { width: pixels.width, height: pixels.height, rgba }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use flate2::Compression;
    use flate2::write::ZlibEncoder;
    use png::{BitDepth, Encoder};

    use super::*;

    fn decode(cmd: &Command, data: Vec<u8>) -> Result<Pixels> {
        super::decode(cmd, data, MAX_BYTES)
    }

    fn zlib(data: &[u8]) -> Vec<u8> {
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn raw_sizes_and_expansion() {
        let cmd = Command::parse(b"f=24,s=2,v=1").unwrap();
        let pixels = decode(&cmd, vec![1, 2, 3, 4, 5, 6]).unwrap();
        assert_eq!(pixels.rgba, [1, 2, 3, 255, 4, 5, 6, 255]);
        assert!(decode(&cmd, vec![0; 5]).is_err());
        assert!(decode(&cmd, vec![0; 7]).is_err());
        assert!(decode(&Command::default(), Vec::new()).is_err());
        assert_eq!(pixel_count(u32::MAX, u32::MAX, MAX_BYTES), Err(TOO_LARGE));
        assert_eq!(pixel_count(8192, 4097, MAX_BYTES), Err(TOO_LARGE));
        assert_eq!(super::decode(&cmd, vec![0; 6], 7).unwrap_err(), TOO_LARGE);
    }

    #[test]
    fn zlib_requires_exact_output_and_complete_stream() {
        let cmd = Command::parse(b"s=1,v=1,o=z").unwrap();
        let mut compressed = zlib(&[1, 2, 3, 4]);
        assert_eq!(decode(&cmd, compressed.clone()).unwrap().rgba, [1, 2, 3, 4]);
        assert!(decode(&cmd, zlib(&[0; 5])).is_err());
        assert!(decode(&cmd, zlib(&[0; 3])).is_err());
        compressed.push(0);
        assert!(decode(&cmd, compressed.clone()).is_err());
        compressed.truncate(compressed.len() - 2);
        assert!(decode(&cmd, compressed).is_err());
    }

    #[test]
    fn indexed_color_preserves_opacity_and_rejects_animation() {
        let mut palette = [[0; 3]; 256];
        palette[255] = [50, 60, 70];
        let cmd = Command::parse(b"s=2,v=1,f=16,o=z").unwrap();
        let pixels = decode(&cmd, zlib(&[255, 0, 255, 128])).unwrap();
        assert_eq!(expand(&pixels, &palette).rgba, [50, 60, 70, 0, 50, 60, 70, 128]);
        let cmd = Command::parse(b"s=1,v=1,f=8,a=f").unwrap();
        assert!(decode(&cmd, vec![255]).is_err());
    }

    #[test]
    fn compressed_png_uses_file_dimensions_and_palette_transparency() {
        let mut png = Vec::new();
        let mut encoder = Encoder::new(&mut png, 2, 1);
        encoder.set_color(ColorType::Indexed);
        encoder.set_depth(BitDepth::One);
        encoder.set_palette([4, 5, 6, 7, 8, 9].as_slice());
        encoder.set_trns([10].as_slice());
        encoder.write_header().unwrap().write_image_data(&[0x40]).unwrap();

        let compressed = zlib(&png);
        let missing_size = Command::parse(b"f=100,o=z").unwrap();
        assert!(decode(&missing_size, compressed.clone()).is_err());
        let header = format!("f=100,o=z,S={},s=1,v=1", png.len());
        let pixels = decode(&Command::parse(header.as_bytes()).unwrap(), compressed).unwrap();
        assert_eq!((pixels.width, pixels.height), (2, 1));
        assert_eq!(pixels.rgba, [4, 5, 6, 10, 7, 8, 9, 255]);
    }

    #[test]
    fn grayscale_png_strips_low_bytes_and_requires_iend() {
        let mut png = Vec::new();
        let mut encoder = Encoder::new(&mut png, 2, 1);
        encoder.set_color(ColorType::GrayscaleAlpha);
        encoder.set_depth(BitDepth::Sixteen);
        encoder.write_header().unwrap().write_image_data(&[1, 2, 3, 4, 5, 6, 7, 8]).unwrap();
        let cmd = Command::parse(b"f=100").unwrap();
        assert_eq!(decode(&cmd, png.clone()).unwrap().rgba, [1, 1, 1, 3, 5, 5, 5, 7]);
        png.pop();
        assert!(decode(&cmd, png).is_err());
    }
}
