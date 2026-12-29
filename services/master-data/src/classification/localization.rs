use super::model::Object;
use crate::domain::validate_article_name;
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::BTreeSet;

const MAX_SYNONYMS: usize = 4;

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Locale {
    De,
    En,
}

impl Locale {
    pub(super) fn term_key(self, term: &str) -> String {
        let code = match self {
            Self::De => "de",
            Self::En => "en",
        };
        format!("{code}:{term}")
    }
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Localizations {
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    de: Option<Translation>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    en: Option<Translation>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Translation {
    label: String,
    #[serde(default)]
    synonyms: Vec<String>,
}

fn present<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Translation>, D::Error> {
    Object::<Translation>::deserialize(deserializer).map(|Object(value)| Some(value))
}

pub(super) fn deserialize<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Localizations, D::Error> {
    Object::<Localizations>::deserialize(deserializer).map(|Object(value)| value)
}

impl Localizations {
    fn get(&self, locale: Locale) -> Option<&Translation> {
        match locale {
            Locale::De => self.de.as_ref(),
            Locale::En => self.en.as_ref(),
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.de.is_none() && self.en.is_none()
    }

    pub(super) fn validate(&self) -> Result<(), &'static str> {
        for translation in [self.de.as_ref(), self.en.as_ref()].into_iter().flatten() {
            validate_article_name(&translation.label)?;
            let synonyms: BTreeSet<_> = translation.synonyms.iter().collect();
            if synonyms.len() != translation.synonyms.len()
                || synonyms.len() > MAX_SYNONYMS
                || synonyms.contains(&translation.label)
            {
                return Err(
                    "A locale accepts up to four distinct synonyms different from its label",
                );
            }
            for synonym in synonyms {
                validate_article_name(synonym)?;
            }
        }
        Ok(())
    }

    /// Every label and synonym.
    pub(super) fn terms(&self) -> impl Iterator<Item = &String> {
        [&self.de, &self.en]
            .into_iter()
            .flatten()
            .flat_map(|translation| {
                std::iter::once(&translation.label).chain(&translation.synonyms)
            })
    }

    pub(super) fn term_keys(&self) -> Vec<String> {
        [Locale::De, Locale::En]
            .into_iter()
            .filter_map(|locale| self.get(locale).map(|translation| (locale, translation)))
            .flat_map(|(locale, translation)| {
                std::iter::once(&translation.label)
                    .chain(&translation.synonyms)
                    .map(move |term| locale.term_key(term))
            })
            .collect()
    }

    pub(super) fn view<'a>(&'a self, locale: Locale, name: &'a str) -> (&'a str, &'a [String]) {
        self.get(locale).map_or((name, &[]), |translation| {
            (translation.label.as_str(), translation.synonyms.as_slice())
        })
    }
}
