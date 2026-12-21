//! Bounded parsing for a single manual purchase line in whole pieces of the
//! configured count unit ([`crate::values::count_unit`], `EA` by default).

use crate::values;

const MAX_PIECES: u64 = 1_000_000;

#[derive(Debug, Eq, PartialEq)]
pub enum ArticleLookup<'a> {
    ExactName(&'a str),
    ExactSku(&'a str),
}

#[derive(Debug, Eq, PartialEq)]
pub struct Intent<'a> {
    article: ArticleLookup<'a>,
    pieces: u32,
}

#[derive(Debug, Eq, PartialEq)]
pub enum InvalidIntent {
    UnsupportedSyntax,
    InvalidArticle,
    InvalidQuantity,
}

impl<'a> Intent<'a> {
    /// Supported forms: `Order <quantity> new <Article name> for the machine`
    /// and `Bestelle` / `Bestell mir bitte <quantity> neue <Article name> für die Maschine`.
    /// The Article name is passed verbatim to Master Data's exact-name lookup.
    pub fn parse(text: &'a str) -> Result<Self, InvalidIntent> {
        if text.len() > 560 || text.chars().any(char::is_control) {
            return Err(InvalidIntent::UnsupportedSyntax);
        }
        let text = text.trim();
        let text = text.strip_suffix('.').unwrap_or(text);
        let (body, adjective, twenty) = if let Some(body) = text
            .strip_prefix("Order ")
            .and_then(|text| text.strip_suffix(" for the machine"))
        {
            (body, "new ", "twenty")
        } else if let Some(body) = text
            .strip_prefix("Bestelle ")
            .or_else(|| text.strip_prefix("Bestell mir bitte "))
            .and_then(|text| text.strip_suffix(" für die Maschine"))
        {
            (body, "neue ", "zwanzig")
        } else {
            return Err(InvalidIntent::UnsupportedSyntax);
        };
        let (count, name) = body
            .split_once(' ')
            .and_then(|(count, rest)| Some((count, rest.strip_prefix(adjective)?)))
            .ok_or(InvalidIntent::UnsupportedSyntax)?;
        let pieces = if count == twenty {
            20
        } else if count.bytes().all(|byte| byte.is_ascii_digit()) {
            values::whole_count(count, MAX_PIECES)
                .and_then(|pieces| u32::try_from(pieces).ok())
                .ok_or(InvalidIntent::InvalidQuantity)?
        } else {
            return Err(InvalidIntent::InvalidQuantity);
        };
        Self::new(ArticleLookup::ExactName(name), pieces)
    }

    /// Structured input uses the same planning path as text. It carries no grants.
    pub fn new(article: ArticleLookup<'a>, pieces: u32) -> Result<Self, InvalidIntent> {
        let valid = match article {
            ArticleLookup::ExactName(name) => {
                !name.trim().is_empty()
                    && name.chars().count() <= 120
                    && !name.chars().any(char::is_control)
            }
            ArticleLookup::ExactSku(sku) => nabs_article_code::is_valid(sku),
        };
        if !valid {
            return Err(InvalidIntent::InvalidArticle);
        }
        if !(1..=MAX_PIECES).contains(&u64::from(pieces)) {
            return Err(InvalidIntent::InvalidQuantity);
        }
        Ok(Self { article, pieces })
    }

    pub fn article(&self) -> &ArticleLookup<'a> {
        &self.article
    }

    pub fn pieces(&self) -> u32 {
        self.pieces
    }
}

#[cfg(test)]
mod tests;
