//! Bounded structural validation of uploaded bytes.
//!
//! A client MIME header, a storage ETag or a magic-number prefix is not
//! evidence of a valid document. Each allowed type is checked for its
//! structure. This is not malware or macro clearance.
use sha2::{Digest, Sha256};
use std::io::{Cursor, Read};

pub(crate) const PDF: &str = "application/pdf";
pub(crate) const EML: &str = "message/rfc822";
pub(crate) const MSG: &str = "application/vnd.ms-outlook";
pub(crate) const MAX_MSG_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const SVG: &str = "image/svg+xml";
pub(crate) const MEDIA_TYPES: [&str; 9] = [
    PDF,
    "image/png",
    "image/jpeg",
    SVG,
    "text/plain",
    "text/csv",
    "application/json",
    EML,
    MSG,
];

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub(crate) fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Returns a stable, non-sensitive reason when the bytes are not a valid `media_type`.
pub(crate) fn validate(media_type: &str, bytes: &[u8]) -> Result<(), &'static str> {
    if bytes.is_empty() {
        return Err("The document is empty");
    }
    match media_type {
        PDF => pdf(bytes),
        "image/png" => png(bytes),
        "image/jpeg" => jpeg(bytes),
        SVG => svg(bytes),
        "text/plain" | "text/csv" => text(bytes),
        "application/json" => serde_json::from_slice::<serde::de::IgnoredAny>(bytes)
            .map(drop)
            .map_err(|_| "The content is not valid JSON"),
        EML => eml(bytes),
        MSG => msg(bytes).ok_or("The content is not a supported Outlook MSG mail file"),
        _ => Err("Unsupported media type"),
    }
}

fn eml(bytes: &[u8]) -> Result<(), &'static str> {
    const INVALID: &str = "The content is not a supported RFC 822 mail file";
    const HEADER_LIMIT: usize = 64 * 1024;
    const LINE_LIMIT: usize = 998;
    let mut remaining = bytes.get(..HEADER_LIMIT).unwrap_or(bytes);
    let mut previous = None;
    let (mut from, mut date) = (None, None);
    while let Some(end) = remaining.iter().position(|&byte| byte == b'\n') {
        let line = &remaining[..end];
        remaining = &remaining[end + 1..];
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            return if from == Some(true) && date == Some(true) {
                Ok(())
            } else {
                Err(INVALID)
            };
        }
        if line.len() > LINE_LIMIT
            || line
                .iter()
                .any(|&byte| matches!(byte, 0..=8 | 10..=31 | 127))
        {
            return Err(INVALID);
        }
        if line.starts_with(b" ") || line.starts_with(b"\t") {
            let field = previous.as_ref().ok_or(INVALID)?;
            if !line.trim_ascii().is_empty() {
                match field {
                    RequiredHeader::From => from = Some(true),
                    RequiredHeader::Date => date = Some(true),
                    RequiredHeader::Other => {}
                }
            }
            continue;
        }
        let colon = line.iter().position(|&byte| byte == b':').ok_or(INVALID)?;
        let name = &line[..colon];
        let value = &line[colon + 1..];
        if name.is_empty() || !name.iter().all(|&byte| matches!(byte, 33..=57 | 59..=126)) {
            return Err(INVALID);
        }
        let present = Some(!value.trim_ascii().is_empty());
        previous = Some(if name.eq_ignore_ascii_case(b"from") {
            if from.is_some() {
                return Err(INVALID);
            }
            from = present;
            RequiredHeader::From
        } else if name.eq_ignore_ascii_case(b"date") {
            if date.is_some() {
                return Err(INVALID);
            }
            date = present;
            RequiredHeader::Date
        } else {
            RequiredHeader::Other
        });
    }
    Err(INVALID)
}

enum RequiredHeader {
    From,
    Date,
    Other,
}

// MS-OXMSG: a top-level Message object has a 32-byte properties header,
// 16-byte property entries, and a separate PidTagMessageClass value stream.
// Check only a bounded Outlook mail subset. Never open body or attachment
// streams. A compound file signature alone also matches unrelated documents.
fn msg(bytes: &[u8]) -> Option<()> {
    const PROPERTIES: &str = "/__properties_version1.0";
    if bytes.len() > MAX_MSG_BYTES {
        return None;
    }
    let mut file = cfb::CompoundFile::open_strict(Cursor::new(bytes)).ok()?;
    let mut properties = file.open_stream(PROPERTIES).ok()?;
    let length = usize::try_from(properties.len()).ok()?;
    if !(48..=64 * 1024).contains(&length) || !(length - 32).is_multiple_of(16) {
        return None;
    }
    let mut header = [0; 32];
    properties.read_exact(&mut header).ok()?;
    if header[..8] != [0; 8] || header[24..] != [0; 8] {
        return None;
    }
    let mut class = None;
    let mut property = [0; 16];
    for _ in 0..(length - 32) / 16 {
        properties.read_exact(&mut property).ok()?;
        let tag = match property[..4] {
            [0x1e, 0x00, 0x1a, 0x00] => ("/__substg1.0_001A001E", false),
            [0x1f, 0x00, 0x1a, 0x00] => ("/__substg1.0_001A001F", true),
            _ => continue,
        };
        if class.replace(tag).is_some() {
            return None;
        }
    }
    let (path, unicode) = class?;
    let mut stream = file.open_stream(path).ok()?;
    let length = usize::try_from(stream.len()).ok()?;
    if !(1..=512).contains(&length) {
        return None;
    }
    let mut buffer = [0; 512];
    let value = &mut buffer[..length];
    stream.read_exact(value).ok()?;
    let name = if unicode {
        let (pairs, remainder) = value.as_chunks::<2>();
        if !remainder.is_empty() {
            return None;
        }
        String::from_utf16(
            &pairs
                .iter()
                .copied()
                .map(u16::from_le_bytes)
                .collect::<Vec<_>>(),
        )
        .ok()?
    } else {
        std::str::from_utf8(value).ok()?.to_owned()
    };
    let name = name.trim_end_matches('\0');
    let suffix = name.strip_prefix("IPM.Note")?;
    (suffix.is_empty()
        || suffix.strip_prefix('.').is_some_and(|suffix| {
            !suffix.is_empty()
                && suffix
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
        }))
    .then_some(())
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn rfind(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .rposition(|window| window == needle)
}

fn pdf(bytes: &[u8]) -> Result<(), &'static str> {
    const INVALID: &str = "The content is not a structurally valid PDF";
    if !(bytes.starts_with(b"%PDF-1.") || bytes.starts_with(b"%PDF-2.")) {
        return Err(INVALID);
    }
    let tail_start = bytes.len().saturating_sub(2048);
    let tail = &bytes[tail_start..];
    let marker = rfind(tail, b"startxref").ok_or(INVALID)?;
    let after = &tail[marker + b"startxref".len()..];
    let mut rest = after.trim_ascii_start();
    let digits = rest.iter().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 || digits > 12 {
        return Err(INVALID);
    }
    let offset: usize = std::str::from_utf8(&rest[..digits])
        .ok()
        .and_then(|value| value.parse().ok())
        .ok_or(INVALID)?;
    rest = rest[digits..].trim_ascii_start();
    if !rest.starts_with(b"%%EOF") || offset >= tail_start + marker {
        return Err(INVALID);
    }
    // The cross-reference offset must name a table or an indirect object.
    let target = &bytes[offset..];
    if !(target.starts_with(b"xref") || target.first().is_some_and(u8::is_ascii_digit)) {
        return Err(INVALID);
    }
    if find(bytes, b" obj").is_none() {
        return Err(INVALID);
    }
    Ok(())
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for byte in data {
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

fn png(bytes: &[u8]) -> Result<(), &'static str> {
    const INVALID: &str = "The content is not a structurally valid PNG";
    const SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
    if !bytes.starts_with(SIGNATURE) {
        return Err(INVALID);
    }
    let (mut position, mut first, mut data, mut end) = (SIGNATURE.len(), true, false, false);
    while position < bytes.len() {
        let header = bytes.get(position..position + 8).ok_or(INVALID)?;
        let length = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
        let kind = &header[4..8];
        let body_end = position
            .checked_add(8)
            .and_then(|value| value.checked_add(length))
            .ok_or(INVALID)?;
        let chunk_end = body_end.checked_add(4).ok_or(INVALID)?;
        let crc = bytes.get(body_end..chunk_end).ok_or(INVALID)?;
        if end || (first && (kind != b"IHDR" || length != 13)) {
            return Err(INVALID);
        }
        if crc32(&bytes[position + 4..body_end]).to_be_bytes() != crc {
            return Err(INVALID);
        }
        first = false;
        data |= kind == b"IDAT";
        end = kind == b"IEND";
        position = chunk_end;
    }
    if data && end { Ok(()) } else { Err(INVALID) }
}

fn jpeg(bytes: &[u8]) -> Result<(), &'static str> {
    const INVALID: &str = "The content is not a structurally valid JPEG";
    if bytes.len() < 4
        || !bytes.starts_with(&[0xFF, 0xD8, 0xFF])
        || !bytes.ends_with(&[0xFF, 0xD9])
        || find(bytes, &[0xFF, 0xDA]).is_none()
    {
        return Err(INVALID);
    }
    Ok(())
}

/// SVG is XML that can run scripts and load other files. Only a self-contained drawing passes:
/// links stay inside the file, and embedded pictures are raster images. Metadata that drawing
/// programs add in their own namespaces does nothing and stays allowed.
fn svg(bytes: &[u8]) -> Result<(), &'static str> {
    const INVALID: &str = "The content is not a structurally valid SVG";
    const ACTIVE: &str = "The SVG contains scripts or refers to other files";
    const NAMESPACE: &str = "http://www.w3.org/2000/svg";
    const XHTML: &str = "http://www.w3.org/1999/xhtml";
    const MAX_NODES: u32 = 100_000;
    let text = std::str::from_utf8(bytes).map_err(|_| INVALID)?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if text.contains("<!ENTITY") {
        return Err("The SVG declares XML entities");
    }
    // Drawing programs write the plain SVG 1.1 DOCTYPE; the parser never loads it.
    let options = roxmltree::ParsingOptions {
        allow_dtd: true,
        nodes_limit: MAX_NODES,
        ..roxmltree::ParsingOptions::default()
    };
    let document = roxmltree::Document::parse_with_options(text, options).map_err(|_| INVALID)?;
    if !document.root_element().has_tag_name((NAMESPACE, "svg")) {
        return Err(INVALID);
    }
    for node in document.descendants() {
        if node
            .pi()
            .is_some_and(|instruction| instruction.target == "xml-stylesheet")
        {
            return Err(ACTIVE);
        }
        if !node.is_element() {
            continue;
        }
        let tag = node.tag_name();
        let name = tag.name().to_ascii_lowercase();
        if tag.namespace() == Some(XHTML)
            || matches!(
                name.as_str(),
                "script" | "foreignobject" | "handler" | "listener"
            )
            || (name == "style" && !local_css(&css_of(node)))
        {
            return Err(ACTIVE);
        }
        for attribute in node.attributes() {
            let key = attribute.name().to_ascii_lowercase();
            let value = attribute.value().trim();
            let local = match (attribute.namespace(), key.as_str()) {
                (_, "href") => value.starts_with('#') || embedded_picture(value),
                (Some(roxmltree::NS_XML_URI), "base") => false,
                // Drawing programs keep their own notes, such as file paths, in a namespace.
                (Some(_), _) => true,
                // An animation could otherwise put an address into a link.
                (None, "attributename") => !value.to_ascii_lowercase().ends_with("href"),
                (None, _) => !key.starts_with("on") && local_css(value),
            };
            if !local {
                return Err(ACTIVE);
            }
        }
    }
    Ok(())
}

/// The whole style sheet of a `style` element: comments can split it into several parts.
fn css_of(style: roxmltree::Node) -> String {
    style.descendants().filter_map(|part| part.text()).collect()
}

fn embedded_picture(value: &str) -> bool {
    ["data:image/png", "data:image/jpeg", "data:image/jpg"]
        .iter()
        .any(|kind| {
            value
                .get(..kind.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(kind))
                && value[kind.len()..].starts_with([';', ','])
        })
}

/// Every `url(...)` names a part of the same file or an embedded picture, and nothing is
/// imported. A backslash could spell either word differently, so none is accepted.
fn local_css(css: &str) -> bool {
    let css = css.to_ascii_lowercase();
    if css.contains("@import") || css.contains('\\') {
        return false;
    }
    css.split("url(").skip(1).all(|rest| {
        let target = rest.trim_start().trim_start_matches(['"', '\'']);
        target.starts_with('#') || embedded_picture(target)
    })
}

fn text(bytes: &[u8]) -> Result<(), &'static str> {
    match std::str::from_utf8(bytes) {
        Ok(text) if !text.contains('\0') => Ok(()),
        _ => Err("The content is not valid UTF-8 text"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(kind: &[u8], data: &[u8]) -> Vec<u8> {
        let mut out = (data.len() as u32).to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        let mut checked = kind.to_vec();
        checked.extend_from_slice(data);
        out.extend_from_slice(&crc32(&checked).to_be_bytes());
        out
    }

    fn sample_png() -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend(chunk(b"IHDR", &[0, 0, 0, 1, 0, 0, 0, 1, 8, 0, 0, 0, 0]));
        bytes.extend(chunk(b"IDAT", &[0x78, 0x9c, 0x63, 0x60, 0, 0, 0, 2, 0, 1]));
        bytes.extend(chunk(b"IEND", &[]));
        bytes
    }

    pub(crate) fn sample_pdf() -> Vec<u8> {
        let body = b"%PDF-1.4\n1 0 obj\n<< /Type /Catalog >>\nendobj\n";
        let xref = body.len();
        let mut bytes = body.to_vec();
        bytes.extend_from_slice(
            format!(
                "xref\n0 1\n0000000000 65535 f \ntrailer\n<< /Size 1 >>\nstartxref\n{xref}\n%%EOF\n"
            )
            .as_bytes(),
        );
        bytes
    }

    #[test]
    fn accepts_structurally_valid_documents() {
        assert!(validate(PDF, &sample_pdf()).is_ok());
        assert!(validate("image/png", &sample_png()).is_ok());
        assert!(validate("text/plain", "Motor datasheet ä".as_bytes()).is_ok());
        assert!(validate("application/json", br#"{"a":1}"#).is_ok());
        assert!(
            validate(
                "image/jpeg",
                &[0xFF, 0xD8, 0xFF, 0xE0, 0xFF, 0xDA, 0, 0xFF, 0xD9]
            )
            .is_ok()
        );
    }

    #[test]
    fn rejects_a_fake_header_with_matching_length_and_checksum() {
        let fake = b"%PDF-1.4 this is not a document";
        assert!(validate(PDF, fake).is_err());
        assert!(validate(PDF, b"").is_err());
        let mut truncated = sample_pdf();
        truncated.truncate(truncated.len() - 10);
        assert!(validate(PDF, &truncated).is_err());
        let mut bad_offset = sample_pdf();
        let last = bad_offset.len();
        bad_offset[last - 12] = b'9';
        assert!(validate(PDF, &bad_offset).is_err());
    }

    #[test]
    fn rejects_corrupt_images_text_and_packages() {
        let mut png = sample_png();
        let middle = png.len() / 2;
        png[middle] ^= 0xFF;
        assert!(validate("image/png", &png).is_err());
        assert!(validate("image/png", b"\x89PNG\r\n\x1a\n").is_err());
        assert!(validate("image/jpeg", b"\xFF\xD8\xFF").is_err());
        assert!(validate("text/plain", &[0xFF, 0xFE, 0x00]).is_err());
        assert!(validate("application/json", b"{").is_err());
        assert!(validate("application/zip", b"PK\x03\x04").is_err());
        assert!(
            validate(
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
                b"PK\x03\x04[Content_Types].xmlPK\x05\x06"
            )
            .is_err()
        );
    }

    #[test]
    fn accepts_svg_drawings_as_drawing_programs_write_them() {
        let drawing = r##"<?xml version="1.0" encoding="UTF-8" standalone="no"?>
<!-- Created with a drawing program -->
<!DOCTYPE svg PUBLIC "-//W3C//DTD SVG 1.1//EN" "http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd">
<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink"
     xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"
     xmlns:inkscape="http://www.inkscape.org/namespaces/inkscape"
     viewBox="0 0 100 40" inkscape:version="1.4 (synthetic)"
     inkscape:export-filename="C:\drawings (1)\logo.png">
  <metadata><rdf:RDF><rdf:Description rdf:resource="http://purl.org/dc/dcmitype/StillImage"/></rdf:RDF></metadata>
  <style>.mark { fill: url(#blend); } .name { fill: #0b5cad }</style>
  <defs><linearGradient id="blend"><stop offset="0" stop-color="#0b5cad"/></linearGradient>
  <path id="mark" d="M0 0h20v20H0z"/></defs>
  <use xlink:href="#mark" class="mark"/><rect style="fill:url('#blend')" width="9" height="9"/>
  <image href="data:image/png;base64,iVBORw0KGgo=" width="1" height="1"/>
</svg>"##;
        assert_eq!(validate(SVG, drawing.as_bytes()), Ok(()));
        let marked = format!("\u{feff}{}", drawing.replace("\n", "\r\n"));
        assert_eq!(validate(SVG, marked.as_bytes()), Ok(()));
    }

    #[test]
    fn rejects_svg_with_scripts_other_files_or_entities() {
        let svg = |inner: &str| {
            format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink">{inner}</svg>"#
            )
        };
        assert_eq!(validate(SVG, svg("<path d='M0 0h1'/>").as_bytes()), Ok(()));
        for inner in [
            "<script>alert(1)</script>",
            "<x:script xmlns:x='http://www.w3.org/1999/xhtml'/>",
            "<foreignObject/>",
            "<x:img xmlns:x='http://www.w3.org/1999/xhtml'/>",
            "<g onload='alert(1)'/>",
            "<a href='https://example.com/'/>",
            "<a xlink:href=' javascript:alert(1)'/>",
            "<use href='other.svg#mark'/>",
            "<image href='file:///etc/hostname'/>",
            "<image href='data:image/svg+xml,&lt;svg/&gt;'/>",
            "<a><set attributeName='xlink:href' to='javascript:alert(1)'/></a>",
            "<style>@import 'other.css';</style>",
            "<style>path { fill: red }<!-- --><![CDATA[@import 'other.css';]]></style>",
            r"<style>@\69mport 'other.css';</style>",
            "<g xml:base='https://example.com/'/>",
            "<style>path { fill: URL( \"https://example.com/a.svg#b\") }</style>",
            r"<style>path { fill: u\72l(https://example.com/a.svg#b) }</style>",
            "<path fill='url(https://example.com/a.svg#b)'/>",
            "<path style='filter:url(//example.com/a.svg#b)'/>",
        ] {
            assert_eq!(
                validate(SVG, svg(inner).as_bytes()),
                Err("The SVG contains scripts or refers to other files"),
                "{inner}"
            );
        }
        let styled = format!(
            "<?xml-stylesheet href='https://example.com/a.css'?>{}",
            svg("")
        );
        assert!(validate(SVG, styled.as_bytes()).is_err());
        let entities = format!(
            "<!DOCTYPE svg [<!ENTITY a 'b'>]>{}",
            svg("<title>&a;</title>")
        );
        assert!(validate(SVG, entities.as_bytes()).is_err());
        for invalid in ["", "<svg", "<svg/>", "<html/>", "not xml", &svg("<g>")] {
            assert!(validate(SVG, invalid.as_bytes()).is_err(), "{invalid}");
        }
        assert!(validate(SVG, b"<svg xmlns='http://www.w3.org/2000/svg'>\xFF</svg>").is_err());
        assert!(validate(SVG, svg(&"<g/>".repeat(100_001)).as_bytes()).is_err());
        // Deep nesting ends in an answer, not in an exhausted stack.
        let deep = 40_000;
        let nested = format!("{}{}", "<g>".repeat(deep), "</g>".repeat(deep));
        let _ = validate(SVG, svg(&nested).as_bytes());
    }

    #[test]
    fn validates_only_the_bounded_outer_mail_headers() {
        assert!(validate(EML, b"From:\r\n sender@example.invalid\r\nDate: Mon, 14 Dec 2026 10:00:00 +0000\r\nContent-Type: text/html\r\n\r\n<b>Untrusted</b>\x00").is_ok());
        assert!(
            validate(
                EML,
                b"From: a@example.invalid\nDate: Mon, 14 Dec 2026 10:00:00 +0000\n\n"
            )
            .is_ok()
        );
        for invalid in [
            &b"From: a@example.invalid\n\n"[..],
            b"From: a@example.invalid\nDate: today\n",
            b"\tOrphan continuation\nFrom: a@example.invalid\nDate: today\n\n",
            b"From: a@example.invalid\nDate: today\nFROM: b@example.invalid\n\n",
            b"From: a@example.invalid\nDate: \0\n\n",
            b"From:\nDate: today\n\n",
        ] {
            assert!(validate(EML, invalid).is_err());
        }
        let long_line = format!(
            "From: a@example.invalid\nDate: today\nX: {}\n\n",
            "a".repeat(998)
        );
        assert!(validate(EML, long_line.as_bytes()).is_err());
        let long_header = format!(
            "From: a@example.invalid\nDate: today\n{}\n",
            "X: a\n".repeat(14_000)
        );
        assert!(validate(EML, long_header.as_bytes()).is_err());
    }

    #[test]
    fn outlook_mail_needs_a_checked_message_class_and_property_stream() {
        use std::io::Write;

        let mut file = cfb::CompoundFile::create(Cursor::new(Vec::new())).unwrap();
        assert!(validate(MSG, file.into_inner().get_ref()).is_err());
        file = cfb::CompoundFile::create(Cursor::new(Vec::new())).unwrap();
        let mut properties = [0; 48];
        properties[32..36].copy_from_slice(&0x001A_001Fu32.to_le_bytes());
        file.create_stream("/__properties_version1.0")
            .unwrap()
            .write_all(&properties)
            .unwrap();
        let class = "/__substg1.0_001A001F";
        for (name, accepted) in [("IPM.Appointment", false), ("IPM.Note", true)] {
            let value: Vec<_> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
            file.create_stream(class)
                .unwrap()
                .write_all(&value)
                .unwrap();
            let bytes = file.into_inner().into_inner();
            assert_eq!(validate(MSG, &bytes).is_ok(), accepted);
            file = cfb::CompoundFile::open_strict(Cursor::new(bytes)).unwrap();
        }
        assert!(validate(MSG, b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1").is_err());
        assert!(validate(MSG, &vec![0; MAX_MSG_BYTES + 1]).is_err());
    }

    #[test]
    fn hashes_and_validates_hex() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(is_sha256_hex(&sha256_hex(b"x")));
        assert!(!is_sha256_hex("ABC"));
    }
}
