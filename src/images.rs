//! PNG/JPEG decoding and SVG rendering for the preview pipeline.
//!
//! Unlike PDFs (rasterized page-by-page through Poppler), images decode
//! directly from the document snapshot. SVG is flattened to pixels once per
//! requested width through resvg; system fonts load once per process.
use crate::document::{DocumentKind, ImageKind};
use anyhow::{Context, Result};
use image::{DynamicImage, ImageReader, Limits};
use resvg::{tiny_skia, usvg};
use std::{
    io::BufReader,
    path::Path,
    sync::{Arc, OnceLock},
};

// Poppler output is capped at 3400px wide; source photos can be larger and
// are decoded at native size before resizing, so allow generous headroom.
const MAX_SOURCE_WIDTH: u32 = 8192;
const MAX_SOURCE_HEIGHT: u32 = 8192;
const MAX_SOURCE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_SVG_BYTES: u64 = 64 * 1024 * 1024;

fn fontdb() -> Arc<usvg::fontdb::Database> {
    static FONTDB: OnceLock<Arc<usvg::fontdb::Database>> = OnceLock::new();
    FONTDB
        .get_or_init(|| {
            let mut db = usvg::fontdb::Database::new();
            db.load_system_fonts();
            Arc::new(db)
        })
        .clone()
}

/// Raster kind is decided by the file extension before snapshotting; the
/// snapshot itself has no extension, so the kind travels with the request.
pub fn rasterize(
    kind: ImageKind,
    path: &Path,
    width: u32,
    cancelled: impl Fn() -> bool,
) -> Result<DynamicImage> {
    let width = width.clamp(1, 3400);
    match kind {
        ImageKind::Raster => raster_image(path, width, &cancelled),
        ImageKind::Svg => raster_svg(path, width, &cancelled),
    }
}

fn raster_image(path: &Path, width: u32, cancelled: &impl Fn() -> bool) -> Result<DynamicImage> {
    let mut reader = ImageReader::new(BufReader::new(
        std::fs::File::open(path).context("image file not found")?,
    ))
    .with_guessed_format()
    .context("unknown image format")?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SOURCE_WIDTH);
    limits.max_image_height = Some(MAX_SOURCE_HEIGHT);
    limits.max_alloc = Some(MAX_SOURCE_BYTES);
    reader.limits(limits);
    let image = reader.decode().context("decode image")?;
    if cancelled() {
        anyhow::bail!("cancelled");
    }
    // Only downscale: enlarging a small icon wastes Kitty transfer bytes.
    let image = if image.width() > width {
        image.resize(
            width,
            u32::MAX,
            image::imageops::FilterType::Triangle,
        )
    } else {
        image
    };
    Ok(image)
}

fn svg_tree(path: &Path) -> Result<usvg::Tree> {
    use std::io::Read;
    let file = std::fs::File::open(path).context("SVG file not found")?;
    let mut bytes = Vec::new();
    file.take(MAX_SVG_BYTES).read_to_end(&mut bytes)?;
    if bytes.len() as u64 >= MAX_SVG_BYTES {
        anyhow::bail!("SVG exceeds {MAX_SVG_BYTES} limit");
    }
    let mut options = usvg::Options::default();
    options.fontdb = fontdb();
    options.resources_dir = path.parent().map(Path::to_path_buf);
    usvg::Tree::from_data(&bytes, &options).context("parse SVG")
}

fn raster_svg(path: &Path, width: u32, cancelled: &impl Fn() -> bool) -> Result<DynamicImage> {
    let tree = svg_tree(path)?;
    if cancelled() {
        anyhow::bail!("cancelled");
    }
    let size = tree.size();
    let scale = (f64::from(width) / f64::from(size.width()))
        .min(13600. / f64::from(size.height()));
    let width = (f64::from(size.width()) * scale).round().clamp(1., 3400.) as u32;
    let height = (f64::from(size.height()) * scale).round().clamp(1., 13600.) as u32;
    let mut pixmap = tiny_skia::Pixmap::new(width, height).context("allocate SVG pixmap")?;
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(scale as f32, scale as f32),
        &mut pixmap.as_mut(),
    );
    image::RgbaImage::from_raw(width, height, pixmap.take())
        .map(DynamicImage::ImageRgba8)
        .context("SVG pixmap conversion")
}

/// Aspect ratio (height/width) and pixel dimensions used for fit-page layout
/// and the title bar.
pub fn probe(kind: ImageKind, path: &Path) -> Result<(f64, Option<(u32, u32)>)> {
    match kind {
        ImageKind::Raster => {
            let (width, height) =
                ImageReader::new(BufReader::new(std::fs::File::open(path)?))
                    .with_guessed_format()?
                    .into_dimensions()
                    .context("read image dimensions")?;
            if width == 0 || height == 0 {
                anyhow::bail!("image has zero dimensions");
            }
            Ok((
                f64::from(height) / f64::from(width),
                Some((width, height)),
            ))
        }
        ImageKind::Svg => {
            let tree = svg_tree(path)?;
            let size = tree.size();
            Ok((
                f64::from(size.height()) / f64::from(size.width()),
                Some((size.width().round() as u32, size.height().round() as u32)),
            ))
        }
    }
}

pub fn kind_of(path: &Path) -> Option<DocumentKind> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    match extension.as_str() {
        "png" | "jpg" | "jpeg" => Some(DocumentKind::Image(ImageKind::Raster)),
        "svg" => Some(DocumentKind::Image(ImageKind::Svg)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(path: &Path, width: u32, height: u32) {
        let image = DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            width,
            height,
            image::Rgb([40, 80, 120]),
        ));
        image.save(path).unwrap();
    }

    #[test]
    fn raster_image_resizes_down_only_and_keeps_aspect() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wide.png");
        png(&path, 1200, 600);
        let (aspect, pixels) = probe(ImageKind::Raster, &path).unwrap();
        assert_eq!(pixels, Some((1200, 600)));
        assert!((aspect - 0.5).abs() < 1e-9);
        let small = rasterize(ImageKind::Raster, &path, 300, || false).unwrap();
        assert_eq!((small.width(), small.height()), (300, 150));
        // Upscaling is refused: tiny sources keep their native pixels.
        let tiny = rasterize(ImageKind::Raster, &path, 3400, || false).unwrap();
        assert_eq!((tiny.width(), tiny.height()), (1200, 600));
        assert!(rasterize(ImageKind::Raster, &path, 300, || true).is_err());
    }

    #[test]
    fn svg_renders_viewbox_geometry_and_text() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vector.svg");
        std::fs::write(
            &path,
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="100" viewBox="0 0 200 100">
                <rect x="0" y="0" width="200" height="100" fill="#204060"/>
                <circle cx="100" cy="50" r="30" fill="white"/>
                <text x="10" y="90" font-size="16" fill="black">Hi</text>
            </svg>"##,
        )
        .unwrap();
        let (aspect, pixels) = probe(ImageKind::Svg, &path).unwrap();
        assert!((aspect - 0.5).abs() < 1e-6, "{aspect}");
        assert_eq!(pixels, Some((200, 100)));
        let image = rasterize(ImageKind::Svg, &path, 400, || false).unwrap();
        assert_eq!((image.width(), image.height()), (400, 200));
        let rgba = image.to_rgba8();
        let corner = rgba.get_pixel(2, 2).0;
        assert!(corner[0] < 80 && corner[2] > 60, "background: {corner:?}");
        let center = rgba.get_pixel(200, 100).0;
        assert!(center[0] > 200, "circle: {center:?}");
    }
}
