//! The sender's letterhead: a revision of the Master Data company profile as Sales keeps it, so
//! every document issued with that revision prints the same header and footer.
use serde::{Deserialize, Serialize};
use std::ops::{Deref, DerefMut};

/// What prints, and whether the company was a small business (§ 19 UStG) in that revision.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Letterhead {
    #[serde(flatten)]
    printed: nabs_letter::Letterhead,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub small_business: bool,
}

impl Deref for Letterhead {
    type Target = nabs_letter::Letterhead;

    fn deref(&self) -> &Self::Target {
        &self.printed
    }
}

impl DerefMut for Letterhead {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.printed
    }
}

/// Whether a document of this sender is written by a small business.
pub(crate) fn small_business(sender: Option<&Letterhead>) -> bool {
    sender.is_some_and(|sender| sender.small_business)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    /// The synthetic letterhead the document tests print, read from a Master Data profile.
    pub(crate) fn letterhead() -> Letterhead {
        serde_json::from_value(json!({
            "id": "6a3c1f0e-0000-4000-8000-000000000001", "revision": 3,
            "legal_name": "Beispiel Maschinenbau GmbH",
            "address": {"street": "Musterstraße 12", "postal_code": "70565",
                        "city": "Stuttgart", "country": "DE"},
            "contact_lines": ["Phone +49 711 000000-0", "info@machine-builder.example.com",
                              "www.machine-builder.example.com"],
            "vat_id": "DE000000001", "register_entry": "Amtsgericht Stuttgart HRB 000001",
            "bank": {"bank_name": "Beispielbank Stuttgart", "iban": "DE22600501010001234567",
                     "bic": "SOLADEST600"},
            "footer_text": "Managing directors: Erika Beispiel, Max Muster",
            "accent_color": "#1F4E79",
            "logo": null, "updated_at": "2026-12-14T09:00:00Z",
            "updated_by": "6a3c1f0e-0000-4000-8000-000000000002",
        }))
        .unwrap()
    }

    /// A 4 x 2 RGBA PNG with a transparent pixel.
    pub(crate) fn logo() -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, 4, 2);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        let mut pixels = [31_u8, 78, 121, 255].repeat(8);
        pixels[3] = 0;
        writer.write_image_data(&pixels).unwrap();
        writer.finish().unwrap();
        bytes
    }

    #[test]
    fn reads_the_profile_accent_and_logo() {
        let mut head = letterhead();
        assert_eq!(head.revision, 3);
        assert_eq!(
            head.sender_line(),
            "Beispiel Maschinenbau GmbH · Musterstraße 12 · 70565 Stuttgart"
        );
        let (r, g, b) = head.accent().unwrap();
        assert!((r - 31.0 / 255.0).abs() < 1e-6 && (g - 78.0 / 255.0).abs() < 1e-6);
        assert!(b > 0.47 && b < 0.48);
        assert!(head.picture().is_none());
        head.logo = Some(logo());
        let picture = head.picture().unwrap();
        assert_eq!((picture.width, picture.height), (4, 2));
        let alpha = miniz_oxide::inflate::decompress_to_vec_zlib(&picture.alpha.unwrap()).unwrap();
        assert_eq!(alpha, [0, 255, 255, 255, 255, 255, 255, 255]);
        head.logo = Some(b"not a png".to_vec());
        assert!(head.picture().is_none());
    }
}
