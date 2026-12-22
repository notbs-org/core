//! Content validation and thumbnails for Article images.
//!
//! The declared media type is never trusted. Every accepted file is fully
//! decoded with the maintained `image` crate (PNG, JPEG or WebP only), under
//! dimension and allocation limits, so a stored image can actually be shown.
//! Decoding runs on the blocking pool behind a small semaphore: a burst of
//! uploads cannot hold more than `MAX_CONCURRENT_DECODES` decoded bitmaps.
//! GIF and SVG are rejected: SVG can carry active content and GIF animation
//! adds no value. Only a company logo may be an SVG, because just its drawn
//! pixels are kept.
use image::{
    DynamicImage, ImageDecoder, ImageEncoder, ImageFormat, ImageReader, Limits,
    codecs::{jpeg::JpegEncoder, png::PngEncoder},
    metadata::Orientation,
};
use resvg::{tiny_skia, usvg};
use std::{
    io::Cursor,
    sync::{Arc, LazyLock},
    time::Duration,
};
use tokio::{sync::Semaphore, time::timeout};

pub(crate) const MAX_SIDE: u32 = 12_000;
const MAX_PIXELS: u64 = 16_000_000;
/// A decoded RGBA bitmap of `MAX_PIXELS` is 64 MB; leave room for decoder state.
const MAX_DECODE_ALLOC: u64 = 192 * 1024 * 1024;
const MAX_CONCURRENT_DECODES: usize = 2;
const DECODE_DEADLINE: Duration = Duration::from_secs(15);
pub(crate) const THUMBNAIL_SIDE: u32 = 256;
const JPEG_QUALITY: u8 = 82;

static DECODES: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(MAX_CONCURRENT_DECODES)));

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Format {
    Png,
    Jpeg,
    Webp,
}

impl Format {
    pub(crate) fn media_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Webp => "image/webp",
        }
    }

    pub(crate) fn from_media_type(value: &str) -> Option<Self> {
        match value {
            "image/png" => Some(Self::Png),
            "image/jpeg" => Some(Self::Jpeg),
            "image/webp" => Some(Self::Webp),
            _ => None,
        }
    }

    fn from_image(format: ImageFormat) -> Option<Self> {
        match format {
            ImageFormat::Png => Some(Self::Png),
            ImageFormat::Jpeg => Some(Self::Jpeg),
            ImageFormat::WebP => Some(Self::Webp),
            _ => None,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Thumbnail {
    pub(crate) format: Format,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) bytes: Vec<u8>,
}

/// A fully decoded and validated image. `width` and `height` are the displayed
/// size after applying the EXIF orientation.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Image {
    pub(crate) format: Format,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) thumbnail: Thumbnail,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Invalid {
    Unsupported,
    Corrupt,
    Dimensions,
    /// Why an SVG logo cannot be drawn, for the person who chose it.
    Svg(&'static str),
    Busy,
}

fn limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(MAX_DECODE_ALLOC);
    limits
}

/// Validates and decodes `bytes`, then derives a small thumbnail.
pub(crate) async fn process(bytes: Vec<u8>) -> Result<Image, Invalid> {
    let permit = timeout(DECODE_DEADLINE, Arc::clone(&DECODES).acquire_owned())
        .await
        .map_err(|_| Invalid::Busy)?
        .map_err(|_| Invalid::Busy)?;
    // The permit moves into the blocking task: a decode cannot be cancelled,
    // so the slot stays taken until it really finishes.
    let work = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        decode(&bytes)
    });
    timeout(DECODE_DEADLINE, work)
        .await
        .map_err(|_| Invalid::Busy)?
        .map_err(|_| Invalid::Busy)?
}

fn classify(error: image::ImageError) -> Invalid {
    match error {
        image::ImageError::Limits(_) => Invalid::Dimensions,
        image::ImageError::Unsupported(_) => Invalid::Unsupported,
        _ => Invalid::Corrupt,
    }
}

fn decode(bytes: &[u8]) -> Result<Image, Invalid> {
    let (format, decoded) = decoded(bytes)?;
    let thumbnail = thumbnail(&decoded)?;
    Ok(Image {
        format,
        width: decoded.width(),
        height: decoded.height(),
        thumbnail,
    })
}

/// The longest sides of a normalized company logo: about 300 dpi for a 100 x 40 mm print box.
pub(crate) const LOGO_BOX: (u32, u32) = (1200, 480);

/// A company logo decoded, oriented, scaled down into [`LOGO_BOX`] and stored as an RGBA PNG,
/// so every document that prints it gets the same pixels.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Logo {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) png: Vec<u8>,
}

/// Validates and normalizes a logo, under the same limits as Article images.
pub(crate) async fn logo(bytes: Vec<u8>) -> Result<Logo, Invalid> {
    let permit = timeout(DECODE_DEADLINE, Arc::clone(&DECODES).acquire_owned())
        .await
        .map_err(|_| Invalid::Busy)?
        .map_err(|_| Invalid::Busy)?;
    let work = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        normalized_logo(&bytes)
    });
    timeout(DECODE_DEADLINE, work)
        .await
        .map_err(|_| Invalid::Busy)?
        .map_err(|_| Invalid::Busy)?
}

fn normalized_logo(bytes: &[u8]) -> Result<Logo, Invalid> {
    let (box_width, box_height) = LOGO_BOX;
    let mut picture = match image::guess_format(bytes) {
        Ok(_) => decoded(bytes)?.1,
        Err(_) => drawn(bytes)?,
    };
    if picture.width() > box_width || picture.height() > box_height {
        picture = picture.resize(box_width, box_height, image::imageops::FilterType::Lanczos3);
    }
    let rgba = picture.to_rgba8();
    let (width, height) = rgba.dimensions();
    let mut png = Vec::new();
    PngEncoder::new(&mut png)
        .write_image(
            rgba.as_raw(),
            width,
            height,
            image::ExtendedColorType::Rgba8,
        )
        .map_err(|_| Invalid::Corrupt)?;
    Ok(Logo { width, height, png })
}

/// Draws an SVG as large as [`LOGO_BOX`] allows. There are no fonts and no image decoders here:
/// the result must not depend on the server, so text and embedded pictures are refused rather
/// than left out without a word. Nothing is read from outside `bytes`.
fn drawn(bytes: &[u8]) -> Result<DynamicImage, Invalid> {
    const MAX_BYTES: usize = 512 * 1024;
    const MAX_NODES: u32 = 20_000;
    const MAX_DEPTH: u32 = 32;
    /// Every drawn part can cover the whole box; this many take about ten seconds at worst.
    const MAX_DRAWN: usize = 5_000;
    const COMPLEX: Invalid =
        Invalid::Svg("The SVG logo is too large or too detailed; simplify it or use a PNG");
    let text = std::str::from_utf8(bytes).map_err(|_| Invalid::Unsupported)?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if text.contains("<!ENTITY") {
        return Err(Invalid::Corrupt);
    }
    if bytes.len() > MAX_BYTES {
        return Err(COMPLEX);
    }
    let options = usvg::roxmltree::ParsingOptions {
        allow_dtd: true,
        nodes_limit: MAX_NODES,
        ..Default::default()
    };
    let document = usvg::roxmltree::Document::parse_with_options(text, options).map_err(
        |error| match error {
            usvg::roxmltree::Error::NodesLimitReached => COMPLEX,
            _ => Invalid::Unsupported,
        },
    )?;
    if document.root_element().tag_name().name() != "svg" {
        return Err(Invalid::Unsupported);
    }
    let not_drawn = |node: usvg::roxmltree::Node| match node.tag_name().name() {
        "image" | "feImage" => true,
        "text" => node
            .descendants()
            .any(|part| part.is_text() && !part.text().unwrap_or_default().trim().is_empty()),
        _ => false,
    };
    if document.descendants().any(not_drawn) {
        return Err(Invalid::Svg(
            "The SVG logo contains text or embedded pictures; convert text to outlines or use a PNG",
        ));
    }
    let options = usvg::Options {
        max_depth: MAX_DEPTH,
        ..usvg::Options::default()
    };
    // Pictures are refused above; the default resolver would read files of this server.
    let resolvers = usvg::Resolvers {
        image_href: usvg::ImageHrefResolver {
            resolve_data: Box::new(|_, _, _, _| None),
            resolve_string: Box::new(|_, _, _| None),
        },
    };
    let tree = usvg::Tree::from_xmltree(&document, &options, &resolvers).map_err(|_| COMPLEX)?;
    if !fits(tree.root(), &mut { MAX_DRAWN }) {
        return Err(COMPLEX);
    }
    let (box_width, box_height) = LOGO_BOX;
    let size = tree.size();
    let scale = (box_width as f32 / size.width()).min(box_height as f32 / size.height());
    let side = |length: f32, longest: u32| ((length * scale).round() as u32).clamp(1, longest);
    let (width, height) = (
        side(size.width(), box_width),
        side(size.height(), box_height),
    );
    let mut canvas = tiny_skia::Pixmap::new(width, height).ok_or(Invalid::Dimensions)?;
    let transform = tiny_skia::Transform::from_scale(scale, scale);
    resvg::render(&tree, transform, &mut canvas.as_mut());
    let mut rgba = Vec::with_capacity(canvas.data().len());
    for pixel in canvas.pixels() {
        let color = pixel.demultiply();
        rgba.extend([color.red(), color.green(), color.blue(), color.alpha()]);
    }
    // An empty drawing would print as a missing logo.
    if rgba.iter().skip(3).step_by(4).all(|&alpha| alpha == 0) {
        return Err(Invalid::Svg("The SVG logo has nothing visible in it"));
    }
    image::RgbaImage::from_raw(width, height, rgba)
        .map(DynamicImage::ImageRgba8)
        .ok_or(Invalid::Corrupt)
}

/// Whether `group` draws at most `left` parts. Patterns, masks and clip paths count each time
/// they are used, because they are drawn each time. A filter step works on whole areas and
/// counts as a hundred parts.
fn fits(group: &usvg::Group, left: &mut usize) -> bool {
    group.children().iter().all(|node| {
        let steps: usize = match node {
            usvg::Node::Group(group) => group
                .filters()
                .iter()
                .map(|filter| filter.nodes().len())
                .sum(),
            _ => 0,
        };
        let Some(rest) = left.checked_sub(1 + 100 * steps) else {
            return false;
        };
        *left = rest;
        let mut within = match node {
            usvg::Node::Group(group) => fits(group, left),
            _ => true,
        };
        node.subroots(|subroot| within = within && fits(subroot, left));
        within
    })
}

fn decoded(bytes: &[u8]) -> Result<(Format, DynamicImage), Invalid> {
    let guessed = image::guess_format(bytes).map_err(|_| Invalid::Unsupported)?;
    let format = Format::from_image(guessed).ok_or(Invalid::Unsupported)?;
    if !ends_where_the_format_ends(format, bytes) {
        return Err(Invalid::Corrupt);
    }
    let mut reader = ImageReader::with_format(Cursor::new(bytes), guessed);
    reader.limits(limits());
    let mut decoder = reader.into_decoder().map_err(classify)?;
    let (width, height) = decoder.dimensions();
    if width == 0
        || height == 0
        || width > MAX_SIDE
        || height > MAX_SIDE
        || u64::from(width) * u64::from(height) > MAX_PIXELS
    {
        return Err(Invalid::Dimensions);
    }
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut decoded = DynamicImage::from_decoder(decoder).map_err(classify)?;
    decoded.apply_orientation(orientation);
    Ok((format, decoded))
}

/// Decoders stop at the end of the picture data. Lenient ones return a partial
/// bitmap for a cut-off JPEG, and none notice data appended after the image,
/// which could make the file a polyglot. Require the format's own end marker.
fn ends_where_the_format_ends(format: Format, bytes: &[u8]) -> bool {
    match format {
        Format::Jpeg => bytes.ends_with(&[0xFF, 0xD9]),
        Format::Png => {
            bytes.ends_with(&[0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82])
        }
        Format::Webp => {
            bytes.len() >= 12
                && bytes[4..8].try_into().is_ok_and(|size: [u8; 4]| {
                    u64::from(u32::from_le_bytes(size)) + 8 == bytes.len() as u64
                })
        }
    }
}

fn thumbnail(decoded: &DynamicImage) -> Result<Thumbnail, Invalid> {
    let small = if decoded.width() <= THUMBNAIL_SIDE && decoded.height() <= THUMBNAIL_SIDE {
        decoded.clone()
    } else {
        decoded.thumbnail(THUMBNAIL_SIDE, THUMBNAIL_SIDE)
    };
    let (width, height) = (small.width(), small.height());
    let mut bytes = Vec::new();
    // Opaque pictures are much smaller as JPEG; keep transparency as PNG.
    let format = if small.color().has_alpha() {
        let rgba = small.to_rgba8();
        PngEncoder::new(&mut bytes)
            .write_image(
                rgba.as_raw(),
                width,
                height,
                image::ExtendedColorType::Rgba8,
            )
            .map_err(|_| Invalid::Corrupt)?;
        Format::Png
    } else {
        let rgb = small.to_rgb8();
        JpegEncoder::new_with_quality(&mut bytes, JPEG_QUALITY)
            .write_image(rgb.as_raw(), width, height, image::ExtendedColorType::Rgb8)
            .map_err(|_| Invalid::Corrupt)?;
        Format::Jpeg
    };
    Ok(Thumbnail {
        format,
        width,
        height,
        bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgb, Rgba};

    fn encode(format: ImageFormat, width: u32, height: u32, alpha: bool) -> Vec<u8> {
        let mut bytes = Cursor::new(Vec::new());
        let picture = if alpha {
            DynamicImage::ImageRgba8(ImageBuffer::from_fn(width, height, |x, y| {
                Rgba([(x % 251) as u8, (y % 241) as u8, 90, 200])
            }))
        } else {
            DynamicImage::ImageRgb8(ImageBuffer::from_fn(width, height, |x, y| {
                Rgb([(x % 251) as u8, (y % 241) as u8, ((x + y) % 255) as u8])
            }))
        };
        picture.write_to(&mut bytes, format).unwrap();
        bytes.into_inner()
    }

    fn crc32(parts: &[&[u8]]) -> u32 {
        let mut crc = !0_u32;
        for byte in parts.iter().flat_map(|part| part.iter()) {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = if crc & 1 == 1 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    async fn accepted(bytes: Vec<u8>) -> Image {
        process(bytes).await.expect("a valid image")
    }

    #[tokio::test]
    async fn normalizes_a_logo_into_the_print_box_as_rgba_png() {
        let wide = logo(encode(ImageFormat::Jpeg, 3000, 600, false))
            .await
            .unwrap();
        assert_eq!((wide.width, wide.height), (1200, 240));
        assert!(wide.png.starts_with(b"\x89PNG"));
        let small = encode(ImageFormat::Png, 300, 100, true);
        let first = logo(small.clone()).await.unwrap();
        assert_eq!((first.width, first.height), (300, 100));
        assert_eq!(logo(small).await.unwrap(), first, "deterministic");
        assert_eq!(
            logo(b"MZ\x90\x00".to_vec()).await.unwrap_err(),
            Invalid::Unsupported
        );
    }

    fn svg(attributes: &str, inner: &str) -> Vec<u8> {
        format!(r#"<svg xmlns="http://www.w3.org/2000/svg" {attributes}>{inner}</svg>"#)
            .into_bytes()
    }

    #[tokio::test]
    async fn draws_an_svg_logo_as_large_as_the_print_box() {
        let mark = "<rect width='50' height='20' fill='#0b5cad'/>\
                    <circle cx='75' cy='10' r='10' fill='#ff0000' fill-opacity='0.5'/>";
        let drawn = logo(svg("viewBox='0 0 100 20'", mark)).await.unwrap();
        assert_eq!((drawn.width, drawn.height), (1200, 240));
        let pixels = image::load_from_memory(&drawn.png).unwrap().to_rgba8();
        assert_eq!(pixels.get_pixel(300, 120).0, [0x0b, 0x5c, 0xad, 255]);
        let half = pixels.get_pixel(900, 120).0;
        assert_eq!(
            (half[0], half[1], half[2]),
            (255, 0, 0),
            "not premultiplied"
        );
        assert!((127..=128).contains(&half[3]), "{half:?}");
        assert_eq!(
            pixels.get_pixel(1199, 0).0[3],
            0,
            "the background stays clear"
        );
        // The same file always gives the same pixels, and a tall one fits the box as well.
        let again = logo(svg("viewBox='0 0 100 20'", mark)).await.unwrap();
        assert_eq!(again, drawn);
        let tall = logo(svg("width='10mm' height='80mm'", mark)).await.unwrap();
        assert_eq!((tall.width, tall.height), (60, 480));
    }

    #[tokio::test]
    async fn refuses_svg_logos_that_would_lose_something() {
        for inner in [
            "<path d='M0 0h9v9z'/><text>Muster GmbH</text>",
            "<text><tspan>Muster</tspan></text>",
            "<image href='data:image/png;base64,iVBORw0KGgo=' width='9' height='9'/>",
            "<filter id='a'><feImage href='/etc/hostname'/></filter>",
        ] {
            let refused = logo(svg("viewBox='0 0 9 9'", inner)).await.unwrap_err();
            let Invalid::Svg(detail) = refused else {
                panic!("{inner}: {refused:?}");
            };
            assert!(detail.contains("convert text to outlines"), "{inner}");
        }
        // Drawing programs leave empty text elements behind.
        let empty = svg("viewBox='0 0 9 9'", "<path d='M0 0h9v9z'/><text> </text>");
        assert!(logo(empty).await.is_ok());
        let nothing = svg("viewBox='0 0 9 9'", "");
        assert_eq!(
            logo(nothing).await.unwrap_err(),
            Invalid::Svg("The SVG logo has nothing visible in it")
        );
        for other in ["<html/>", "<svg", "Muster GmbH"] {
            let refused = logo(other.into()).await.unwrap_err();
            assert_eq!(refused, Invalid::Unsupported, "{other}");
        }
    }

    #[tokio::test]
    async fn an_svg_logo_cannot_exhaust_the_service() {
        // Each level draws the one before ten times.
        let nested = |levels: u32| {
            let mut inner = String::from("<defs><path id='a0' d='M0 0h9v9z'/>");
            for level in 1..=levels {
                let uses = format!("<use href='#a{}'/>", level - 1).repeat(10);
                inner.push_str(&format!("<g id='a{level}'>{uses}</g>"));
            }
            inner + &format!("</defs><use href='#a{levels}'/>")
        };
        assert!(logo(svg("viewBox='0 0 9 9'", &nested(2))).await.is_ok());
        // A pattern of many parts counts for every shape it fills.
        let pattern = format!(
            "<pattern id='p' width='1' height='1'>{}</pattern>{}",
            "<path d='M0 0h9v9z'/>".repeat(100),
            "<path fill='url(#p)' d='M0 0h9v9z'/>".repeat(100)
        );
        let deep = format!(
            "{}<path d='M0 0h9v9z'/>{}",
            "<g opacity='.9'>".repeat(9_000),
            "</g>".repeat(9_000)
        );
        let filters = format!(
            "<filter id='f'><feTurbulence baseFrequency='.1'/></filter>{}",
            "<path filter='url(#f)' d='M0 0h9v9z'/>".repeat(60)
        );
        let long = format!("<path d='{}'/>", "M0 0h9v9z".repeat(60_000));
        for (name, inner) in [
            ("ten thousand shapes", nested(4)),
            ("a billion shapes", nested(9)),
            ("pattern", pattern),
            ("deep", deep),
            ("filters", filters),
            ("nodes", "<g/>".repeat(20_001)),
            ("long", long),
        ] {
            let refused = logo(svg("viewBox='0 0 9 9'", &inner)).await.unwrap_err();
            assert!(
                matches!(refused, Invalid::Svg(detail) if detail.contains("simplify")),
                "{name}: {refused:?}"
            );
        }
        let entities = "<!DOCTYPE svg [<!ENTITY a 'b'>]><svg xmlns='http://www.w3.org/2000/svg'/>";
        assert_eq!(logo(entities.into()).await.unwrap_err(), Invalid::Corrupt);
    }

    #[tokio::test]
    async fn decodes_real_png_jpeg_and_webp_and_builds_a_thumbnail() {
        let png = accepted(encode(ImageFormat::Png, 640, 320, true)).await;
        assert_eq!((png.format, png.width, png.height), (Format::Png, 640, 320));
        assert_eq!(png.thumbnail.format, Format::Png);
        assert_eq!((png.thumbnail.width, png.thumbnail.height), (256, 128));

        let jpeg = accepted(encode(ImageFormat::Jpeg, 300, 900, false)).await;
        assert_eq!(
            (jpeg.format, jpeg.width, jpeg.height),
            (Format::Jpeg, 300, 900)
        );
        assert_eq!(jpeg.thumbnail.format, Format::Jpeg);
        assert_eq!((jpeg.thumbnail.width, jpeg.thumbnail.height), (85, 256));
        assert!(image::load_from_memory(&jpeg.thumbnail.bytes).is_ok());

        let webp = accepted(encode(ImageFormat::WebP, 64, 48, true)).await;
        assert_eq!(
            (webp.format, webp.width, webp.height),
            (Format::Webp, 64, 48)
        );
    }

    #[tokio::test]
    async fn small_images_are_not_enlarged() {
        let small = accepted(encode(ImageFormat::Png, 8, 6, false)).await;
        assert_eq!((small.thumbnail.width, small.thumbnail.height), (8, 6));
    }

    #[tokio::test]
    async fn rejects_truncated_and_padded_files_of_every_format() {
        for format in [ImageFormat::Png, ImageFormat::Jpeg, ImageFormat::WebP] {
            let good = encode(format, 128, 96, false);
            for cut in [good.len() - 1, good.len() / 2, 40] {
                assert_eq!(
                    process(good[..cut].to_vec()).await.unwrap_err(),
                    Invalid::Corrupt,
                    "{format:?} cut at {cut}"
                );
            }
            let mut padded = good.clone();
            padded.extend_from_slice(b"<script>alert(1)</script>");
            assert_eq!(
                process(padded).await.unwrap_err(),
                Invalid::Corrupt,
                "{format:?} padded"
            );
        }
        assert_eq!(process(Vec::new()).await.unwrap_err(), Invalid::Unsupported);
    }

    #[tokio::test]
    async fn rejects_damaged_picture_data() {
        // Flip bytes in the compressed PNG stream: its checksums must fail.
        let good = encode(ImageFormat::Png, 128, 96, false);
        let mut damaged = good.clone();
        let middle = damaged.len() / 2;
        damaged[middle] ^= 0xFF;
        assert_eq!(process(damaged).await.unwrap_err(), Invalid::Corrupt);
    }

    #[tokio::test]
    async fn rejects_headers_without_picture_data() {
        // A PNG with only IHDR and IEND has no IDAT and cannot be displayed.
        let mut png = Vec::from(*b"\x89PNG\r\n\x1a\n");
        let mut ihdr = Vec::new();
        ihdr.extend(4_u32.to_be_bytes());
        ihdr.extend(3_u32.to_be_bytes());
        ihdr.extend([8, 2, 0, 0, 0]);
        for (kind, data) in [(b"IHDR", ihdr.as_slice()), (b"IEND", &[][..])] {
            png.extend(u32::try_from(data.len()).unwrap().to_be_bytes());
            png.extend(kind);
            png.extend(data);
            png.extend(crc32(&[kind, data]).to_be_bytes());
        }
        assert_eq!(process(png).await.unwrap_err(), Invalid::Corrupt);

        // A WebP extended header with no picture payload.
        let mut webp = Vec::from(*b"RIFF");
        webp.extend(22_u32.to_le_bytes());
        webp.extend(*b"WEBPVP8X");
        webp.extend(10_u32.to_le_bytes());
        webp.extend([0, 0, 0, 0, 3, 0, 0, 2, 0, 0]);
        assert_eq!(process(webp).await.unwrap_err(), Invalid::Corrupt);

        // A JPEG with markers but no scan data.
        let jpeg = vec![
            0xFF, 0xD8, 0xFF, 0xC0, 0, 11, 8, 0, 3, 0, 4, 1, 1, 0x11, 0, 0xFF, 0xD9,
        ];
        assert_eq!(process(jpeg).await.unwrap_err(), Invalid::Corrupt);
    }

    #[tokio::test]
    async fn rejects_other_formats_and_active_content() {
        assert_eq!(
            process(b"GIF89a\x01\x00\x01\x00\x00\x00\x00;".to_vec())
                .await
                .unwrap_err(),
            Invalid::Unsupported
        );
        assert_eq!(
            process(b"<svg xmlns='http://www.w3.org/2000/svg'><script/></svg>".to_vec())
                .await
                .unwrap_err(),
            Invalid::Unsupported
        );
        assert_eq!(
            process(b"MZ\x90\x00".to_vec()).await.unwrap_err(),
            Invalid::Unsupported
        );
    }

    #[tokio::test]
    async fn dimension_limits_apply_before_pixels_are_decoded() {
        let wide = encode(ImageFormat::Png, MAX_SIDE + 1, 1, false);
        assert_eq!(process(wide).await.unwrap_err(), Invalid::Dimensions);
        let large = encode(ImageFormat::Png, 4001, 4001, false);
        assert_eq!(process(large).await.unwrap_err(), Invalid::Dimensions);
    }
}
