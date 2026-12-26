//! Why a line of an invoice is taxed or tax-free. Within Germany a line has its VAT rate; goods
//! to a business in another EU country, services to one and goods leaving the EU are invoiced
//! without VAT, each with its own reason on the invoice. A small business (§ 19 UStG) bills
//! everything without VAT.
use super::{Customer, Letterhead};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TaxCase {
    #[default]
    Domestic,
    /// Goods to a business in another EU country.
    EuDelivery,
    /// A service to a business in another EU country: the customer owes the VAT.
    ReverseCharge,
    /// Goods to a country outside the EU.
    Export,
    /// Sold by a small business: exempt under § 19 UStG, whatever the article's rate.
    SmallBusiness,
}

const EU: [&str; 27] = [
    "AT", "BE", "BG", "CY", "CZ", "DE", "DK", "EE", "ES", "FI", "FR", "GR", "HR", "HU", "IE", "IT",
    "LT", "LU", "LV", "MT", "NL", "PL", "PT", "RO", "SE", "SI", "SK",
];

pub(crate) fn in_eu(country: &str) -> bool {
    EU.contains(&country)
}

/// The country a company sells from; without a company profile it is Germany.
pub(crate) fn home(seller: Option<&Letterhead>) -> &str {
    seller.map_or(HOME, |seller| seller.address.country.as_str())
}

pub(crate) const HOME: &str = "DE";

impl TaxCase {
    pub(crate) fn is_domestic(&self) -> bool {
        *self == Self::Domestic
    }

    /// Within the EU the invoice needs the customer's VAT ID.
    pub(crate) fn needs_vat_id(self) -> bool {
        matches!(self, Self::EuDelivery | Self::ReverseCharge)
    }

    /// The case that fits a line for this customer, if it is not a domestic one. Without a VAT
    /// ID a customer in the EU counts as a private person, who pays the VAT.
    pub(crate) fn suggested(customer: &Customer, service: bool, home: &str) -> Option<Self> {
        let country = if service {
            &customer.profile.address.country
        } else {
            customer.delivery_country()
        };
        if country == home {
            return None;
        }
        match (in_eu(country) && in_eu(home), service) {
            (true, _) if customer.vat_id().is_none() => None,
            (true, true) => Some(Self::ReverseCharge),
            (true, false) => Some(Self::EuDelivery),
            (false, true) => None,
            (false, false) => Some(Self::Export),
        }
    }

    /// The key the booking batch maps to an account; domestic lines go by their rate.
    pub(crate) fn key(self) -> Option<&'static str> {
        match self {
            Self::Domestic => None,
            Self::EuDelivery => Some("eu_delivery"),
            Self::ReverseCharge => Some("reverse_charge"),
            Self::Export => Some("export"),
            Self::SmallBusiness => Some("small_business"),
        }
    }

    /// The reason the invoice names, in English and German.
    pub(crate) fn reason(self) -> Option<(&'static str, &'static str)> {
        match self {
            Self::Domestic => None,
            Self::EuDelivery => Some((
                "VAT-exempt intra-Community supply",
                "Steuerfreie innergemeinschaftliche Lieferung",
            )),
            Self::ReverseCharge => Some((
                "Reverse charge: the recipient owes the VAT",
                "Steuerschuldnerschaft des Leistungsempfängers",
            )),
            Self::Export => Some(("VAT-exempt export", "Steuerfreie Ausfuhrlieferung")),
            Self::SmallBusiness => Some((
                "VAT-exempt: small business under section 19 of the German VAT Act (UStG)",
                "Steuerfrei nach § 19 UStG (Kleinunternehmer)",
            )),
        }
    }

    /// The code of the reason in an e-invoice; a small business has only the reason.
    pub(crate) fn reason_code(self) -> Option<&'static str> {
        match self {
            Self::Domestic | Self::SmallBusiness => None,
            Self::EuDelivery => Some("VATEX-EU-IC"),
            Self::ReverseCharge => Some("VATEX-EU-AE"),
            Self::Export => Some("VATEX-EU-G"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_case_follows_the_country_the_vat_id_and_what_is_sold() {
        let customer = |country: &str, vat_id: Option<&str>| -> Customer {
            let address = json!({"street": "Example 1", "postal_code": "1010", "city": "Example",
                                 "country": country});
            serde_json::from_value(json!({
                "id": uuid::Uuid::from_u128(1), "revision": 1, "code": "C-1", "name": "Example",
                "profile": {"address": address, "delivery_address": address, "payment_days": 30,
                            "currency": "EUR", "language": "de", "vat_id": vat_id},
            }))
            .unwrap()
        };
        let case = |country, vat_id, service| {
            TaxCase::suggested(&customer(country, vat_id), service, home(None))
        };
        assert_eq!(case("DE", Some("DE123456789"), false), None);
        assert_eq!(
            case("AT", Some("ATU12345678"), false),
            Some(TaxCase::EuDelivery)
        );
        assert_eq!(
            case("AT", Some("ATU12345678"), true),
            Some(TaxCase::ReverseCharge)
        );
        assert_eq!(case("AT", None, false), None);
        assert_eq!(case("CH", None, false), Some(TaxCase::Export));
        assert_eq!(case("CH", None, true), None);
    }
}
