use std::collections::HashSet;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use image::codecs::avif::AvifEncoder;
use image::codecs::gif::{GifDecoder, GifEncoder};
use image::codecs::webp::WebPDecoder;
use image::{AnimationDecoder, DynamicImage, Frame, GenericImageView, ImageEncoder, ImageFormat, RgbaImage};
use serde::{Deserialize, Serialize};

static RESERVED_PATHS: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();

fn reserved_paths() -> &'static Mutex<HashSet<PathBuf>> {
    RESERVED_PATHS.get_or_init(|| Mutex::new(HashSet::new()))
}

struct ReservedPathGuard(Option<PathBuf>);

impl ReservedPathGuard {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }
}

impl Drop for ReservedPathGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            if let Ok(mut guard) = reserved_paths().lock() {
                guard.remove(&path);
            }
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessOptions {
    #[serde(default)]
    pub target_format: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    pub compression_mode: Option<String>,
    #[serde(default)]
    pub quality: Option<u8>,
    #[serde(default)]
    pub lossless: Option<bool>,
    #[serde(default)]
    pub max_width: Option<String>,
    #[serde(default)]
    pub target_size_bytes: Option<u64>,
    #[serde(default)]
    pub svg_mode: Option<String>,
    #[serde(default)]
    pub output_dir: Option<String>,
    #[serde(default)]
    pub suffix: Option<String>,
    #[serde(default)]
    pub replace_original: Option<bool>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessResult {
    pub success: bool,
    pub input_path: String,
    pub output_path: String,
    pub input_size: u64,
    pub output_size: u64,
    pub savings_bytes: u64,
    pub savings_percent: f64,
    pub duration_ms: u128,
    pub target_format: String,
    pub exif_sanitized: bool,
    pub is_animated: bool,
    pub calibrated_quality: Option<u8>,
    pub error: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScannedFile {
    pub path: String,
    pub name: String,
    pub size: u64,
    pub ext: String,
}

fn same_format_ext(a: &str, b: &str) -> bool {
    fn norm(s: &str) -> &str {
        if s == "jpeg" { "jpg" } else { s }
    }
    norm(a) == norm(b)
}

/// Atomically write output bytes via a sibling temp file and rename
fn write_bytes_atomically(dest: &Path, data: &[u8]) -> Result<(), String> {
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    let file_name = dest
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("output");
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_path = parent.join(format!(".pixelslim-tmp-{}-{}-{}", file_name, pid, nanos));

    if let Err(e) = fs::write(&tmp_path, data) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("Failed to write temporary output: {}", e));
    }
    if let Err(e) = fs::rename(&tmp_path, dest) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("Failed to finalize output file: {}", e));
    }
    Ok(())
}

/// Determine unique destination path with collision avoidance and cross-thread reservation
fn resolve_output_path(
    input_path: &Path,
    target_format: &str,
    suffix: &str,
    output_dir: Option<&str>,
    replace_original: bool,
) -> Result<(PathBuf, ReservedPathGuard), String> {
    let input_parent = input_path.parent().unwrap_or_else(|| Path::new("."));
    let parent = match output_dir {
        Some(dir) if !dir.trim().is_empty() => {
            let dir_path = Path::new(dir.trim());
            if !dir_path.exists() {
                fs::create_dir_all(dir_path)
                    .map_err(|e| format!("Failed to create output folder '{}': {}", dir, e))?;
            }
            dir_path.to_path_buf()
        }
        _ => input_parent.to_path_buf(),
    };

    let file_stem = input_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("image");
    let input_ext = input_path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_lowercase();

    let out_ext = match target_format {
        "webp" => "webp",
        "png" => "png",
        "jpg" | "jpeg" => "jpg",
        "svg" => "svg",
        "avif" => "avif",
        "gif" => "gif",
        _ => input_ext.as_str(),
    };

    let mut guard = reserved_paths().lock().expect("path lock poisoned");

    if replace_original
        && same_format_ext(out_ext, &input_ext)
        && suffix.is_empty()
        && parent == input_parent
    {
        let p = input_path.to_path_buf();
        guard.insert(p.clone());
        return Ok((p.clone(), ReservedPathGuard::new(p)));
    }

    let base_name = format!("{}{}.{}", file_stem, suffix, out_ext);
    let mut final_path = parent.join(&base_name);

    if (final_path.exists() || guard.contains(&final_path)) && !replace_original {
        let mut counter = 1;
        while final_path.exists() || guard.contains(&final_path) {
            let candidate = format!("{}{}-{}.{}", file_stem, suffix, counter, out_ext);
            final_path = parent.join(&candidate);
            counter += 1;
        }
    }

    guard.insert(final_path.clone());
    Ok((final_path.clone(), ReservedPathGuard::new(final_path)))
}

/// Minify SVG text by stripping XML declarations, DOCTYPEs, comments, and inter-tag whitespace
fn minify_svg(svg_content: &str) -> String {
    let mut stripped = String::with_capacity(svg_content.len());
    let mut rest = svg_content;

    while !rest.is_empty() {
        if rest.starts_with("<!--") {
            if let Some(end) = rest.find("-->") {
                rest = &rest[end + 3..];
                continue;
            }
            break;
        }
        if rest.starts_with("<?xml") {
            if let Some(end) = rest.find("?>") {
                rest = &rest[end + 2..];
                continue;
            }
        }
        if rest.starts_with("<!DOCTYPE") {
            if let Some(end) = rest.find('>') {
                rest = &rest[end + 1..];
                continue;
            }
        }
        if let Some(ch) = rest.chars().next() {
            stripped.push(ch);
            rest = &rest[ch.len_utf8()..];
        }
    }

    // Safely collapse whitespace between closing and opening tags (`>   <` -> `><`)
    // and normalize line breaks outside text nodes without mangling attribute spacing.
    let mut out = String::with_capacity(stripped.len());
    let mut in_tag = false;
    let mut in_quote: Option<char> = None;
    let mut pending_ws = false;

    for ch in stripped.chars() {
        if let Some(q) = in_quote {
            out.push(ch);
            if ch == q {
                in_quote = None;
            }
            continue;
        }

        if in_tag {
            if ch == '"' || ch == '\'' {
                if pending_ws && !out.ends_with([' ', '<']) {
                    out.push(' ');
                }
                pending_ws = false;
                in_quote = Some(ch);
                out.push(ch);
            } else if ch.is_whitespace() {
                pending_ws = true;
            } else if ch == '>' {
                pending_ws = false;
                in_tag = false;
                out.push('>');
            } else {
                if pending_ws && !out.ends_with([' ', '<', '=']) {
                    out.push(' ');
                }
                pending_ws = false;
                out.push(ch);
            }
        } else if ch == '<' {
            pending_ws = false;
            in_tag = true;
            out.push('<');
        } else if ch.is_whitespace() {
            if !out.ends_with('>') {
                pending_ws = true;
            }
        } else {
            if pending_ws {
                out.push(' ');
                pending_ws = false;
            }
            out.push(ch);
        }
    }

    out.trim().to_string()
}

/// Decode any supported raster image (including AVIF via pure-Rust rav1d) into a DynamicImage
pub fn decode_to_dynamic_image(input_path: &Path) -> Result<DynamicImage, String> {
    let ext = input_path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_lowercase())
        .unwrap_or_default();

    if ext == "avif" {
        let bytes = fs::read(input_path).map_err(|e| format!("Failed to read AVIF: {}", e))?;
        let avif_img = oxideav_avif::decode(&bytes)
            .map_err(|e| format!("Failed to decode AVIF: {}", e))?;
        let w = avif_img.width();
        let h = avif_img.height();
        let rgba = avif_img.to_rgba8();
        return RgbaImage::from_raw(w, h, rgba)
            .map(DynamicImage::ImageRgba8)
            .ok_or_else(|| "Invalid AVIF RGBA8 dimensions".to_string());
    }

    image::open(input_path).map_err(|e| format!("Failed to open image: {}", e))
}

fn decode_animated_frames(input_path: &Path, input_ext: &str) -> Option<Vec<Frame>> {
    let bytes = fs::read(input_path).ok()?;
    match input_ext {
        "gif" => {
            let decoder = GifDecoder::new(Cursor::new(bytes)).ok()?;
            let frames: Vec<Frame> = decoder.into_frames().filter_map(|f| f.ok()).collect();
            if frames.len() > 1 {
                Some(frames)
            } else {
                None
            }
        }
        "webp" => {
            let decoder = WebPDecoder::new(Cursor::new(bytes)).ok()?;
            if !decoder.has_animation() {
                return None;
            }
            let frames: Vec<Frame> = decoder.into_frames().filter_map(|f| f.ok()).collect();
            if frames.len() > 1 {
                Some(frames)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn resize_if_needed(img: DynamicImage, max_width_limit: Option<u32>) -> DynamicImage {
    if let Some(limit) = max_width_limit {
        let (w, h) = img.dimensions();
        if w > limit && limit > 0 {
            let new_h = ((h as f64) * (limit as f64 / w as f64)).round().max(1.0) as u32;
            return img.resize_exact(limit, new_h, image::imageops::FilterType::Lanczos3);
        }
    }
    img
}

/// Quantize 32-bit RGBA image to high-efficiency 8-bit indexed palette using pngquant algorithm
fn compress_png_quantized(
    rgba: &RgbaImage,
    width: u32,
    height: u32,
    quality: u8,
) -> Result<Vec<u8>, String> {
    let mut attr = imagequant::new();
    attr.set_speed(4)
        .map_err(|e| format!("imagequant speed error: {:?}", e))?;

    let q_max = quality.clamp(10, 100);
    let q_min = (q_max as f32 * 0.5).round() as u8;
    attr.set_quality(q_min, q_max)
        .map_err(|e| format!("imagequant quality error: {:?}", e))?;

    let (w, h) = (width as usize, height as usize);
    let pixels: Vec<imagequant::RGBA> = rgba
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| imagequant::RGBA::new(c[0], c[1], c[2], c[3]))
        .collect();

    let mut liq_img = attr
        .new_image(pixels, w, h, 0.0)
        .map_err(|e| format!("imagequant new_image error: {:?}", e))?;

    let mut res = attr
        .quantize(&mut liq_img)
        .map_err(|e| format!("imagequant quantize error: {:?}", e))?;
    res.set_dithering_level(1.0)
        .map_err(|e| format!("imagequant dithering error: {:?}", e))?;

    let (palette, indexed_pixels) = res
        .remapped(&mut liq_img)
        .map_err(|e| format!("imagequant remapping error: {:?}", e))?;

    let mut png_buf = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png_buf, width, height);
        encoder.set_color(png::ColorType::Indexed);
        encoder.set_depth(png::BitDepth::Eight);

        let mut rgb_palette = Vec::with_capacity(palette.len() * 3);
        let mut trns = Vec::with_capacity(palette.len());
        let mut has_transparency = false;

        for c in &palette {
            rgb_palette.push(c.r);
            rgb_palette.push(c.g);
            rgb_palette.push(c.b);
            trns.push(c.a);
            if c.a < 255 {
                has_transparency = true;
            }
        }

        encoder.set_palette(&rgb_palette);
        if has_transparency {
            while let Some(&255) = trns.last() {
                trns.pop();
            }
            if !trns.is_empty() {
                encoder.set_trns(&trns);
            }
        }

        let mut writer = encoder
            .write_header()
            .map_err(|e| format!("PNG header error: {:?}", e))?;
        writer
            .write_image_data(&indexed_pixels)
            .map_err(|e| format!("PNG data error: {:?}", e))?;
    }

    Ok(png_buf)
}

fn encode_png_bytes(img: &DynamicImage, quality: u8, lossless: bool) -> Result<Vec<u8>, String> {
    let (width, height) = img.dimensions();
    let mut final_png_data = Vec::new();
    let rgba = img.to_rgba8();

    if !lossless {
        if let Ok(quantized) = compress_png_quantized(&rgba, width, height, quality) {
            final_png_data = quantized;
        }
    }

    if final_png_data.is_empty() {
        img.write_to(&mut Cursor::new(&mut final_png_data), ImageFormat::Png)
            .map_err(|e| format!("PNG encode failed: {}", e))?;
    }

    let mut oxi_opts = oxipng::Options::from_preset(1);
    oxi_opts.strip = oxipng::StripChunks::Safe;
    Ok(oxipng::optimize_from_memory(&final_png_data, &oxi_opts).unwrap_or(final_png_data))
}

fn encode_webp_bytes(rgba: &RgbaImage, quality: u8, lossless: bool) -> Vec<u8> {
    let encoder = webp::Encoder::from_rgba(rgba, rgba.width(), rgba.height());
    let memory = if lossless {
        encoder.encode_lossless()
    } else {
        encoder.encode(quality as f32)
    };
    memory.to_vec()
}

fn encode_jpeg_bytes(rgb: &image::RgbImage, quality: u8) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality);
    encoder
        .encode(
            rgb,
            rgb.width(),
            rgb.height(),
            image::ExtendedColorType::Rgb8,
        )
        .map_err(|e| format!("JPEG encode failed: {}", e))?;
    Ok(buf)
}

fn encode_avif_bytes(
    img: &DynamicImage,
    quality: u8,
    lossless: bool,
    speed: u8,
) -> Result<Vec<u8>, String> {
    let q = if lossless { 100 } else { quality.clamp(1, 100) };
    let rgba = img.to_rgba8();
    let mut buf = Vec::new();
    let encoder = AvifEncoder::new_with_speed_quality(&mut buf, speed.clamp(1, 10), q);
    encoder
        .write_image(
            &rgba,
            rgba.width(),
            rgba.height(),
            image::ExtendedColorType::Rgba8,
        )
        .map_err(|e| format!("AVIF encode failed: {}", e))?;
    Ok(buf)
}

fn encode_animated_webp(
    frames: Vec<Frame>,
    max_width_limit: Option<u32>,
    quality: u8,
    lossless: bool,
) -> Result<Vec<u8>, String> {
    let resized_frames: Vec<(RgbaImage, i32)> = frames
        .into_iter()
        .map(|f| {
            let (numer, denom) = f.delay().numer_denom_ms();
            let delay_ms = numer.checked_div(denom).unwrap_or(100).max(16) as i32;
            let dyn_img = DynamicImage::ImageRgba8(f.into_buffer());
            let resized = resize_if_needed(dyn_img, max_width_limit).to_rgba8();
            (resized, delay_ms)
        })
        .collect();

    let (w, h) = resized_frames
        .first()
        .map(|(img, _)| img.dimensions())
        .ok_or_else(|| "Animated image has no frames".to_string())?;

    let mut config = webp::WebPConfig::new().map_err(|_| "Failed to init WebPConfig".to_string())?;
    config.quality = quality as f32;
    config.lossless = if lossless { 1 } else { 0 };

    let mut encoder = webp::AnimEncoder::new(w, h, &config);
    let mut timestamp = 0i32;
    for (img, delay_ms) in &resized_frames {
        encoder.add_frame(webp::AnimFrame::from_rgba(img.as_raw(), w, h, timestamp));
        timestamp = timestamp.saturating_add(*delay_ms);
    }

    let mem = encoder
        .try_encode()
        .map_err(|e| format!("Animated WebP encode failed: {:?}", e))?;
    Ok(mem.to_vec())
}

fn encode_animated_gif(frames: Vec<Frame>, max_width_limit: Option<u32>) -> Result<Vec<u8>, String> {
    let resized_frames: Vec<Frame> = frames
        .into_iter()
        .map(|f| {
            let delay = f.delay();
            let dyn_img = DynamicImage::ImageRgba8(f.into_buffer());
            let resized = resize_if_needed(dyn_img, max_width_limit).to_rgba8();
            Frame::from_parts(resized, 0, 0, delay)
        })
        .collect();

    let mut buf = Vec::new();
    {
        let mut encoder = GifEncoder::new_with_speed(&mut buf, 10);
        encoder
            .set_repeat(image::codecs::gif::Repeat::Infinite)
            .map_err(|e| format!("GIF repeat setup failed: {}", e))?;
        encoder
            .encode_frames(resized_frames)
            .map_err(|e| format!("GIF encode failed: {}", e))?;
    }
    Ok(buf)
}

fn vectorize_to_svg(img: &DynamicImage, svg_mode: &str) -> Result<String, String> {
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let color_image = vtracer::ColorImage {
        pixels: rgba.into_raw(),
        width: w as usize,
        height: h as usize,
    };

    let preset = if svg_mode.eq_ignore_ascii_case("trace") {
        vtracer::Preset::Bw
    } else {
        vtracer::Preset::Poster
    };

    let mut cfg = vtracer::Config::from_preset(preset);
    cfg.simplify = Some(1.5);
    let pipeline = cfg
        .build()
        .map_err(|e| format!("SVG vectorize config error: {:?}", e))?;
    let raw_svg = pipeline
        .to_svg(&color_image)
        .map_err(|e| format!("SVG vectorization failed: {:?}", e))?;
    Ok(minify_svg(&raw_svg))
}

fn calibrate_target_size<F>(
    min_q: u8,
    max_q: u8,
    target_bytes: u64,
    mut encode_fn: F,
) -> Result<(Vec<u8>, u8), String>
where
    F: FnMut(u8) -> Result<Vec<u8>, String>,
{
    let mut low = min_q;
    let mut high = max_q.max(min_q);
    let mut best_q = low;
    let mut best_data: Option<Vec<u8>> = None;

    while low <= high {
        let mid = low + (high - low) / 2;
        let candidate = encode_fn(mid)?;
        if (candidate.len() as u64) <= target_bytes {
            best_q = mid;
            best_data = Some(candidate);
            if mid == u8::MAX {
                break;
            }
            low = mid + 1;
        } else if mid == 0 {
            break;
        } else {
            high = mid - 1;
        }
    }

    if let Some(data) = best_data {
        Ok((data, best_q))
    } else {
        // Even minimum quality exceeded target ceiling; return smallest achievable result
        let fallback = encode_fn(min_q)?;
        Ok((fallback, min_q))
    }
}

/// Process a single image using native high-speed Rust libraries
pub fn process_image_file(input_path_str: &str, options: &ProcessOptions) -> Result<ProcessResult, String> {
    let start_time = Instant::now();
    let input_path = Path::new(input_path_str);

    if !input_path.exists() {
        return Err(format!("Input file does not exist: {}", input_path_str));
    }

    let input_meta = fs::metadata(input_path).map_err(|e| e.to_string())?;
    let input_size = input_meta.len();
    let input_ext = input_path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_lowercase();

    let requested_format = options
        .target_format
        .as_deref()
        .unwrap_or("original")
        .to_lowercase();
    let target_format = if requested_format == "original" {
        input_ext.clone()
    } else {
        requested_format
    };

    let suffix = options.suffix.as_deref().unwrap_or("");
    let replace_original = options.replace_original.unwrap_or(false);
    let (output_path, _path_guard) = resolve_output_path(
        input_path,
        &target_format,
        suffix,
        options.output_dir.as_deref(),
        replace_original,
    )?;

    let max_width_limit: Option<u32> = options
        .max_width
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .and_then(|s| s.parse().ok());
    let quality = options.quality.unwrap_or(82).clamp(1, 100);
    let lossless = options.lossless.unwrap_or(false);
    let svg_mode = options.svg_mode.as_deref().unwrap_or("posterize");
    let is_smart = options.compression_mode.as_deref().unwrap_or("smart") == "smart";
    let mut calibrated_quality: Option<u8> = None;

    // 1. SVG input -> minified SVG
    if input_ext == "svg" {
        if target_format != "svg" {
            return Err("Converting SVG to raster formats is not supported; select SVG or Keep Original.".to_string());
        }
        let svg_data = fs::read_to_string(input_path).map_err(|e| e.to_string())?;
        let minified = minify_svg(&svg_data);
        write_bytes_atomically(&output_path, minified.as_bytes())?;

        let output_size = fs::metadata(&output_path).map(|m| m.len()).unwrap_or(0);
        let savings_bytes = input_size.saturating_sub(output_size);
        let savings_percent = if input_size > 0 {
            (savings_bytes as f64 / input_size as f64) * 100.0
        } else {
            0.0
        };

        return Ok(ProcessResult {
            success: true,
            input_path: input_path_str.to_string(),
            output_path: output_path.to_string_lossy().to_string(),
            input_size,
            output_size,
            savings_bytes,
            savings_percent: (savings_percent * 10.0).round() / 10.0,
            duration_ms: start_time.elapsed().as_millis(),
            target_format: "SVG".to_string(),
            exif_sanitized: true,
            is_animated: false,
            calibrated_quality: None,
            error: None,
        });
    }

    // 2. Animated GIF / WebP handling when preserving animation
    let animated_frames = decode_animated_frames(input_path, &input_ext);
    let is_animated = animated_frames.is_some();

    if let Some(frames) = animated_frames {
        if target_format == "webp" || target_format == "gif" {
            let encoded = if target_format == "webp" {
                encode_animated_webp(frames, max_width_limit, quality, lossless)?
            } else {
                encode_animated_gif(frames, max_width_limit)?
            };

            write_bytes_atomically(&output_path, &encoded)?;
            let output_size = fs::metadata(&output_path).map(|m| m.len()).unwrap_or(0);
            let savings_bytes = input_size.saturating_sub(output_size);
            let savings_percent = if input_size > 0 {
                (savings_bytes as f64 / input_size as f64) * 100.0
            } else {
                0.0
            };

            return Ok(ProcessResult {
                success: true,
                input_path: input_path_str.to_string(),
                output_path: output_path.to_string_lossy().to_string(),
                input_size,
                output_size,
                savings_bytes,
                savings_percent: (savings_percent * 10.0).round() / 10.0,
                duration_ms: start_time.elapsed().as_millis(),
                target_format: target_format.to_uppercase(),
                exif_sanitized: true,
                is_animated: true,
                calibrated_quality: None,
                error: None,
            });
        }
    }

    // 3. Static raster decode + optional Lanczos3 resize
    let img = resize_if_needed(decode_to_dynamic_image(input_path)?, max_width_limit);

    // 4. Raster -> SVG vectorization via vtracer
    if target_format == "svg" {
        let svg_output = vectorize_to_svg(&img, svg_mode)?;
        write_bytes_atomically(&output_path, svg_output.as_bytes())?;

        let output_size = fs::metadata(&output_path).map(|m| m.len()).unwrap_or(0);
        let savings_bytes = input_size.saturating_sub(output_size);
        let savings_percent = if input_size > 0 {
            (savings_bytes as f64 / input_size as f64) * 100.0
        } else {
            0.0
        };

        return Ok(ProcessResult {
            success: true,
            input_path: input_path_str.to_string(),
            output_path: output_path.to_string_lossy().to_string(),
            input_size,
            output_size,
            savings_bytes,
            savings_percent: (savings_percent * 10.0).round() / 10.0,
            duration_ms: start_time.elapsed().as_millis(),
            target_format: "SVG".to_string(),
            exif_sanitized: true,
            is_animated,
            calibrated_quality: None,
            error: None,
        });
    }

    // 5. Encode to target raster format in memory
    let mut output_bytes: Vec<u8> = match target_format.as_str() {
        "webp" => {
            let rgba = img.to_rgba8();
            encode_webp_bytes(&rgba, quality, lossless)
        }
        "png" => {
            let mut best_png = encode_png_bytes(&img, quality, lossless)?;
            if is_smart && input_ext == "png" && max_width_limit.is_none() {
                if let Ok(orig_bytes) = fs::read(input_path) {
                    let mut oxi_opts = oxipng::Options::from_preset(2);
                    oxi_opts.strip = oxipng::StripChunks::Safe;
                    if let Ok(oxi_orig) = oxipng::optimize_from_memory(&orig_bytes, &oxi_opts) {
                        if oxi_orig.len() < best_png.len() {
                            best_png = oxi_orig;
                        }
                    }
                }
            }
            best_png
        }
        "jpg" | "jpeg" => {
            let rgb = img.to_rgb8();
            encode_jpeg_bytes(&rgb, if lossless { 100 } else { quality })?
        }
        "avif" => encode_avif_bytes(&img, quality, lossless, 6)?,
        "gif" => {
            let mut buf = Vec::new();
            img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Gif)
                .map_err(|e| format!("GIF encode failed: {}", e))?;
            buf
        }
        _ => {
            let rgba = img.to_rgba8();
            encode_webp_bytes(&rgba, quality, lossless)
        }
    };

    // 6. Target Size calibration (binary search quality down to fit ceiling)
    if let Some(target_bytes) = options.target_size_bytes {
        if !lossless && (output_bytes.len() as u64) > target_bytes {
            match target_format.as_str() {
                "webp" => {
                    let rgba = img.to_rgba8();
                    let max_q = quality.saturating_sub(1).max(10);
                    let (calibrated, best_q) = calibrate_target_size(10, max_q, target_bytes, |q| {
                        Ok(encode_webp_bytes(&rgba, q, false))
                    })?;
                    output_bytes = calibrated;
                    calibrated_quality = Some(best_q);
                }
                "jpg" | "jpeg" => {
                    let rgb = img.to_rgb8();
                    let max_q = quality.saturating_sub(1).max(10);
                    let (calibrated, best_q) = calibrate_target_size(10, max_q, target_bytes, |q| {
                        encode_jpeg_bytes(&rgb, q)
                    })?;
                    output_bytes = calibrated;
                    calibrated_quality = Some(best_q);
                }
                "png" => {
                    let max_q = quality.saturating_sub(1).max(10);
                    let (calibrated, best_q) = calibrate_target_size(10, max_q, target_bytes, |q| {
                        encode_png_bytes(&img, q, false)
                    })?;
                    output_bytes = calibrated;
                    calibrated_quality = Some(best_q);
                }
                "avif" => {
                    let max_q = quality.saturating_sub(1).max(15);
                    let (calibrated, best_q) = calibrate_target_size(15, max_q, target_bytes, |q| {
                        encode_avif_bytes(&img, q, false, 7)
                    })?;
                    output_bytes = calibrated;
                    calibrated_quality = Some(best_q);
                }
                _ => {}
            }
        }
    }

    write_bytes_atomically(&output_path, &output_bytes)?;

    let output_size = fs::metadata(&output_path).map(|m| m.len()).unwrap_or(0);
    let savings_bytes = input_size.saturating_sub(output_size);
    let savings_percent = if input_size > 0 {
        (savings_bytes as f64 / input_size as f64) * 100.0
    } else {
        0.0
    };

    Ok(ProcessResult {
        success: true,
        input_path: input_path_str.to_string(),
        output_path: output_path.to_string_lossy().to_string(),
        input_size,
        output_size,
        savings_bytes,
        savings_percent: (savings_percent * 10.0).round() / 10.0,
        duration_ms: start_time.elapsed().as_millis(),
        target_format: target_format.to_uppercase(),
        exif_sanitized: true,
        is_animated,
        calibrated_quality,
        error: None,
    })
}

/// Recursively scan directory for supported image files
pub fn scan_dir_for_images(dir_path: &str) -> Vec<ScannedFile> {
    let supported_exts = ["png", "jpg", "jpeg", "webp", "svg", "gif", "avif"];
    let mut files = Vec::new();

    for entry in walkdir::WalkDir::new(dir_path)
        .follow_links(true)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        if entry.file_type().is_file() {
            let path = entry.path();
            if let Some(ext) = path
                .extension()
                .and_then(|s| s.to_str())
                .map(|s| s.to_lowercase())
            {
                if supported_exts.contains(&ext.as_str()) {
                    if let Ok(meta) = fs::metadata(path) {
                        files.push(ScannedFile {
                            path: path.to_string_lossy().to_string(),
                            name: path
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("")
                                .to_string(),
                            size: meta.len(),
                            ext: ext.to_uppercase(),
                        });
                    }
                }
            }
        }
    }
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_test_image(width: u32, height: u32) -> DynamicImage {
        let mut img = RgbaImage::new(width, height);
        for (x, y, pixel) in img.enumerate_pixels_mut() {
            let r = ((x * 255) / width.max(1)) as u8;
            let g = ((y * 255) / height.max(1)) as u8;
            let b = (((x + y) * 127) / (width + height).max(1)) as u8;
            *pixel = image::Rgba([r, g, b, 255]);
        }
        DynamicImage::ImageRgba8(img)
    }

    #[test]
    fn test_png_quantization_savings() {
        let input_path = "../assets/icon.png";
        if !Path::new(input_path).exists() {
            return;
        }
        let tmp_dir = std::env::temp_dir();
        let opts = ProcessOptions {
            target_format: Some("png".to_string()),
            compression_mode: Some("smart".to_string()),
            quality: Some(82),
            lossless: Some(false),
            max_width: None,
            target_size_bytes: None,
            svg_mode: None,
            output_dir: Some(tmp_dir.to_string_lossy().to_string()),
            suffix: Some("-test-quantized".to_string()),
            replace_original: Some(false),
        };
        let res = process_image_file(input_path, &opts).expect("processing failed");
        let _ = fs::remove_file(&res.output_path);
        assert!(
            res.savings_percent > 40.0,
            "Expected at least 40% reduction, got {}%",
            res.savings_percent
        );
    }

    #[test]
    fn test_resolve_output_path_preserves_suffix_on_collision() {
        let tmp_dir = std::env::temp_dir().join("pixelslim_collision_test");
        let _ = fs::create_dir_all(&tmp_dir);
        let input = tmp_dir.join("photo.png");
        let existing = tmp_dir.join("photo-min.webp");
        fs::write(&input, b"in").unwrap();
        fs::write(&existing, b"out").unwrap();

        let (resolved, _guard) = resolve_output_path(&input, "webp", "-min", None, false).unwrap();
        assert_eq!(resolved, tmp_dir.join("photo-min-1.webp"));

        let jpeg_input = tmp_dir.join("pic.jpeg");
        fs::write(&jpeg_input, b"in").unwrap();
        let (replaced, _guard2) = resolve_output_path(&jpeg_input, "jpg", "", None, true).unwrap();
        assert_eq!(replaced, jpeg_input);

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_minify_svg_strips_comments_and_xml_decl() {
        let raw = r#"<?xml version="1.0" encoding="UTF-8"?>
<!-- Generator: Test -->
<!DOCTYPE svg PUBLIC "-//W3C//DTD SVG 1.1//EN" "http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd">
<svg   width="24"   height="24" >
  <circle cx="12" cy="12" r="10" />
  <text x="2" y="10">Hello   World</text>
</svg>"#;
        let minified = minify_svg(raw);
        assert!(!minified.contains("<?xml"));
        assert!(!minified.contains("Generator"));
        assert!(!minified.contains("<!DOCTYPE"));
        assert!(minified.contains("><circle"));
        assert!(minified.contains("<text x=\"2\" y=\"10\">Hello World</text>"));
    }

    #[test]
    fn test_raster_to_svg_vectorization() {
        let img = make_test_image(32, 32);
        let poster = vectorize_to_svg(&img, "posterize").expect("posterize SVG failed");
        let trace = vectorize_to_svg(&img, "trace").expect("trace SVG failed");
        assert!(poster.contains("<svg") && poster.contains("</svg>"));
        assert!(trace.contains("<svg") && trace.contains("</svg>"));
    }

    #[test]
    fn test_avif_encode_and_decode_roundtrip() {
        let tmp_dir = std::env::temp_dir().join("pixelslim_avif_test");
        let _ = fs::create_dir_all(&tmp_dir);
        let avif_path = tmp_dir.join("sample.avif");

        let img = make_test_image(32, 32);
        let avif_bytes = encode_avif_bytes(&img, 70, false, 6).expect("AVIF encode failed");
        fs::write(&avif_path, &avif_bytes).unwrap();

        let decoded = decode_to_dynamic_image(&avif_path).expect("AVIF decode failed");
        assert_eq!(decoded.dimensions(), (32, 32));

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_jpeg_target_size_calibration() {
        let tmp_dir = std::env::temp_dir().join("pixelslim_jpeg_target_test");
        let _ = fs::create_dir_all(&tmp_dir);
        let input = tmp_dir.join("gradient.png");
        make_test_image(256, 256)
            .save_with_format(&input, ImageFormat::Png)
            .unwrap();

        let opts = ProcessOptions {
            target_format: Some("jpg".to_string()),
            compression_mode: Some("target-size".to_string()),
            quality: Some(95),
            lossless: Some(false),
            max_width: None,
            target_size_bytes: Some(4096),
            svg_mode: None,
            output_dir: Some(tmp_dir.to_string_lossy().to_string()),
            suffix: Some("-target".to_string()),
            replace_original: Some(false),
        };
        let res = process_image_file(input.to_str().unwrap(), &opts).expect("JPEG target failed");
        assert!(res.output_size <= 4096, "Expected <= 4096 bytes, got {}", res.output_size);
        assert!(res.calibrated_quality.is_some());

        let _ = fs::remove_dir_all(&tmp_dir);
    }
}
