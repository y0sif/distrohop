//! Screenshots: `virsh screenshot` gives PNG or PPM depending on libvirt and qemu.
//! distrohop saves PNG and reads the pixels to tell a boot splash from a desktop.

use std::fs::File;
use std::io::{BufReader, BufWriter, Read};
use std::path::Path;

use anyhow::{Context, Result, bail};

/// 8-bit RGB pixels, row by row.
pub struct Rgb {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

const PNG_MAGIC: &[u8] = b"\x89PNG\r\n\x1a\n";

pub fn is_png(path: &Path) -> Result<bool> {
    let mut magic = [0u8; 8];
    let mut f = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    Ok(f.read_exact(&mut magic).is_ok() && magic == PNG_MAGIC)
}

pub fn load(path: &Path) -> Result<Rgb> {
    if is_png(path)? {
        load_png(path)
    } else {
        load_ppm(&std::fs::read(path).with_context(|| format!("reading {}", path.display()))?)
    }
}

fn load_png(path: &Path) -> Result<Rgb> {
    let mut decoder = png::Decoder::new(BufReader::new(File::open(path)?));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info()?;
    let mut buf = vec![0; reader.output_buffer_size().context("PNG too large")?];
    let info = reader.next_frame(&mut buf)?;
    let samples = info.color_type.samples();
    let data = &buf[..info.buffer_size()];
    let mut pixels = Vec::with_capacity(info.width as usize * info.height as usize * 3);
    for row in data.chunks(info.line_size) {
        for px in row.chunks(samples).take(info.width as usize) {
            match px {
                [g] | [g, _] => pixels.extend_from_slice(&[*g, *g, *g]),
                [r, g, b] | [r, g, b, _] => pixels.extend_from_slice(&[*r, *g, *b]),
                _ => bail!("unexpected PNG pixel layout"),
            }
        }
    }
    Ok(Rgb {
        width: info.width,
        height: info.height,
        pixels,
    })
}

/// Binary PPM (P6), 8 bits per sample.
fn load_ppm(data: &[u8]) -> Result<Rgb> {
    let mut fields = Vec::new();
    let mut i = 0;
    while fields.len() < 4 {
        while i < data.len() && data[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < data.len() && data[i] == b'#' {
            while i < data.len() && data[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        let start = i;
        while i < data.len() && !data[i].is_ascii_whitespace() {
            i += 1;
        }
        if start == i {
            bail!("truncated PPM header");
        }
        fields.push(std::str::from_utf8(&data[start..i])?.to_string());
    }
    i += 1; // the single whitespace byte before the pixels
    if fields[0] != "P6" || fields[3] != "255" {
        bail!("not an 8-bit binary PPM");
    }
    let width: u32 = fields[1].parse()?;
    let height: u32 = fields[2].parse()?;
    let len = width as usize * height as usize * 3;
    let pixels = data
        .get(i..i + len)
        .context("PPM shorter than its header says")?
        .to_vec();
    Ok(Rgb {
        width,
        height,
        pixels,
    })
}

pub fn save_png(img: &Rgb, path: &Path) -> Result<()> {
    let file = File::create(path).with_context(|| format!("creating {}", path.display()))?;
    let mut encoder = png::Encoder::new(BufWriter::new(file), img.width, img.height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(&img.pixels)?;
    writer.finish()?;
    Ok(())
}

/// Share of pixels brighter than about 6% luma. A boot splash on black is about
/// 0.02, a desktop with its wallpaper about 0.98.
pub fn lit_fraction(img: &Rgb) -> f64 {
    let total = img.pixels.len() / 3;
    if total == 0 {
        return 0.0;
    }
    let lit = img
        .pixels
        .as_chunks::<3>()
        .0
        .iter()
        .filter(|p| {
            let luma =
                0.2126 * f64::from(p[0]) + 0.7152 * f64::from(p[1]) + 0.0722 * f64::from(p[2]);
            luma > 15.0
        })
        .count();
    lit as f64 / total as f64
}

/// Takes a screenshot of `domain` and writes it to `out` as PNG, using `scratch`
/// for virsh's own file.
pub fn shot(domain: &str, scratch: &Path, out: &Path) -> Result<()> {
    crate::libvirt::screenshot(domain, scratch)?;
    if is_png(scratch)? {
        std::fs::copy(scratch, out).with_context(|| format!("writing {}", out.display()))?;
    } else {
        save_png(&load(scratch)?, out)?;
    }
    let _ = std::fs::remove_file(scratch);
    Ok(())
}
