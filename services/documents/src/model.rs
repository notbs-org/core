//! Persisted records, validated inputs and public views.
//!
//! Mongo records are separate from the wire DTOs: storage locators, command
//! hashes and tombstone state never appear in a response.
use mongodb::bson::{DateTime, Document, doc};
use nabs_identity::Scope;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub(crate) const MAX_REFERENCES: usize = 10;
pub(crate) const MAX_TITLE_CHARS: usize = 200;
pub(crate) const MAX_DESCRIPTION_CHARS: usize = 2000;
pub(crate) const MAX_FILE_NAME_CHARS: usize = 120;
pub(crate) const MAX_CATEGORIES: i64 = 200;

pub(crate) const STAGED: &str = "staged";
pub(crate) const WRITING: &str = "writing";
pub(crate) const STORED: &str = "stored";
pub(crate) const RELEASED: &str = "released";
pub(crate) const REJECTED: &str = "rejected";
pub(crate) const ABANDONED: &str = "abandoned";
pub(crate) const CLEANED: &str = "cleaned";

pub(crate) fn scoped(scope: Scope) -> Document {
    doc! { "tenant_id": scope.tenant.to_string(), "organization_id": scope.organization.to_string() }
}

pub(crate) fn rfc3339(value: DateTime) -> String {
    // Fixed millisecond precision keeps the strings sortable.
    let text = value
        .try_to_rfc3339_string()
        .unwrap_or_else(|_| "1970-01-01T00:00:00.000Z".into());
    let body = text.trim_end_matches('Z');
    match body.split_once('.') {
        Some((seconds, fraction)) => format!("{seconds}.{fraction:0<3}Z"),
        None => format!("{body}.000Z"),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Entity {
    pub(crate) kind: String,
    pub(crate) id: Uuid,
}

impl Entity {
    pub(crate) fn key(&self) -> String {
        format!("{}:{}", self.kind, self.id)
    }

    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        valid_kind(&self.kind)
            .then_some(())
            .ok_or("Entity kind must be lowercase letters, digits and hyphens")?;
        if self.id.is_nil() {
            return Err("Entity ID must not be nil");
        }
        Ok(())
    }
}

pub(crate) fn valid_kind(kind: &str) -> bool {
    let mut bytes = kind.bytes();
    kind.len() <= 32
        && bytes.next().is_some_and(|b| b.is_ascii_lowercase())
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Kinds every organization has without configuring them: the files a machine
/// builder keeps on an article, by code with their English and German names. Configured
/// categories add to these.
pub(crate) const BUILT_IN_CATEGORIES: [(&str, &str, &str); 3] = [
    ("drawing", "Drawing", "Zeichnung"),
    ("supplier-quote", "Supplier quote", "Lieferantenangebot"),
    ("data-sheet", "Data sheet", "Datenblatt"),
];

/// The German name of a built-in category that no configured category replaced.
pub(crate) fn german_category_name(record: &CategoryRecord) -> Option<&'static str> {
    let code = record.id.strip_prefix("built-in:")?;
    BUILT_IN_CATEGORIES
        .into_iter()
        .find(|(built_in, _, _)| *built_in == code)
        .map(|(_, _, german)| german)
}

pub(crate) fn built_in_category(scope: Scope, code: &str) -> Option<CategoryRecord> {
    let (code, name, _) = BUILT_IN_CATEGORIES
        .into_iter()
        .find(|(built_in, _, _)| *built_in == code)?;
    Some(CategoryRecord {
        id: format!("built-in:{code}"),
        tenant_id: scope.tenant.to_string(),
        organization_id: scope.organization.to_string(),
        code: code.to_owned(),
        name: name.to_owned(),
        description: None,
        created_at: DateTime::from_millis(0),
        created_by: String::new(),
    })
}

pub(crate) fn valid_category_code(code: &str) -> bool {
    let mut bytes = code.bytes();
    code.len() <= 40
        && bytes.next().is_some_and(|b| b.is_ascii_lowercase())
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

pub(crate) fn text(
    value: &str,
    max_chars: usize,
    multiline: bool,
    what: &'static str,
) -> Result<String, &'static str> {
    let trimmed = value.trim();
    let allowed = |c: char| !c.is_control() || (multiline && c == '\n');
    let bidi = |c: char| matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    if trimmed.is_empty() || trimmed.chars().count() > max_chars {
        return Err(what);
    }
    if !trimmed.chars().all(|c| allowed(c) && !bidi(c)) {
        return Err(what);
    }
    Ok(trimmed.to_owned())
}

pub(crate) fn title(value: &str) -> Result<String, &'static str> {
    text(
        value,
        MAX_TITLE_CHARS,
        false,
        "Title must be 1-200 printable characters",
    )
}

pub(crate) fn description(value: &str) -> Result<String, &'static str> {
    text(
        value,
        MAX_DESCRIPTION_CHARS,
        true,
        "Description must be 1-2000 printable characters",
    )
}

pub(crate) fn file_name(value: &str) -> Result<String, &'static str> {
    const INVALID: &str = "File name must be 1-120 printable characters without path separators";
    let name = text(value, MAX_FILE_NAME_CHARS, false, INVALID)?;
    if name == "." || name == ".." || name.contains(['/', '\\', '"']) {
        return Err(INVALID);
    }
    Ok(name)
}

/// A lowercase sort key and bounded word prefixes for the directory search.
pub(crate) fn search_terms(title: &str, file_name: &str) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    for word in title
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .chain(
            file_name
                .to_lowercase()
                .split(|c: char| !c.is_alphanumeric()),
        )
    {
        if !word.is_empty() && !terms.iter().any(|known| known == word) && terms.len() < 48 {
            terms.push(word.chars().take(40).collect());
        }
    }
    terms
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Link {
    pub(crate) kind: String,
    pub(crate) id: String,
    pub(crate) linked_at: DateTime,
    pub(crate) linked_by: String,
}

impl Link {
    pub(crate) fn entity(&self) -> Option<Entity> {
        Some(Entity {
            kind: self.kind.clone(),
            id: Uuid::try_parse(&self.id).ok()?,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct CurrentVersion {
    pub(crate) file_name: String,
    pub(crate) media_type: String,
    pub(crate) size_bytes: i64,
    // Absent on documents released before 1.7.
    #[serde(default)]
    pub(crate) released_at: Option<DateTime>,
    #[serde(default)]
    pub(crate) released_by: Option<String>,
    #[serde(default)]
    pub(crate) released_by_name: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct DocumentRecord {
    #[serde(rename = "_id")]
    pub(crate) id: String,
    pub(crate) tenant_id: String,
    pub(crate) organization_id: String,
    pub(crate) title: String,
    pub(crate) title_key: String,
    pub(crate) search_terms: Vec<String>,
    pub(crate) description: Option<String>,
    pub(crate) category: Option<String>,
    pub(crate) revision: i64,
    pub(crate) current_version: i64,
    pub(crate) current: CurrentVersion,
    pub(crate) links: Vec<Link>,
    pub(crate) link_keys: Vec<String>,
    pub(crate) created_at: DateTime,
    /// The owner of a document in the inbox: who uploaded it, or the person a mail to the
    /// assistant came from.
    pub(crate) created_by: String,
    pub(crate) updated_at: DateTime,
    pub(crate) updated_by: String,
    /// The mail address a file from the assistant mailbox came from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) received_from: Option<String>,
}

impl DocumentRecord {
    pub(crate) fn references(&self) -> Option<Vec<Entity>> {
        self.links.iter().map(Link::entity).collect()
    }

    /// Not yet filed to any record: it waits in its owner's inbox.
    pub(crate) fn in_inbox(&self) -> bool {
        self.links.is_empty()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct VersionRecord {
    #[serde(rename = "_id")]
    pub(crate) id: String,
    pub(crate) tenant_id: String,
    pub(crate) organization_id: String,
    pub(crate) document_id: String,
    pub(crate) version: i64,
    pub(crate) file_name: String,
    pub(crate) media_type: String,
    pub(crate) size_bytes: i64,
    pub(crate) sha256: String,
    pub(crate) storage_key: String,
    pub(crate) upload_id: String,
    pub(crate) released_at: DateTime,
    pub(crate) released_by: String,
    /// The uploader's display name from the sign-in token, when it had one.
    #[serde(default)]
    pub(crate) released_by_name: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct NewDocument {
    pub(crate) title: String,
    pub(crate) description: Option<String>,
    pub(crate) category: Option<String>,
    pub(crate) references: Vec<Entity>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct UploadRecord {
    #[serde(rename = "_id")]
    pub(crate) id: String,
    pub(crate) tenant_id: String,
    pub(crate) organization_id: String,
    pub(crate) actor_id: String,
    pub(crate) command_id: String,
    pub(crate) declaration: String,
    pub(crate) document_id: String,
    pub(crate) new_document: Option<NewDocument>,
    pub(crate) expected_version: i64,
    pub(crate) file_name: String,
    pub(crate) media_type: String,
    pub(crate) size_bytes: i64,
    pub(crate) sha256: String,
    pub(crate) storage_key: String,
    pub(crate) state: String,
    #[serde(default)]
    pub(crate) write_attempts: Option<i32>,
    #[serde(default)]
    pub(crate) discarded_keys: Vec<String>,
    pub(crate) claim_until: Option<DateTime>,
    pub(crate) expires_at: DateTime,
    pub(crate) created_at: DateTime,
    pub(crate) reason: Option<String>,
    pub(crate) version: Option<i64>,
    pub(crate) released_at: Option<DateTime>,
    pub(crate) first_delete_at: Option<DateTime>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct CategoryRecord {
    #[serde(rename = "_id")]
    pub(crate) id: String,
    pub(crate) tenant_id: String,
    pub(crate) organization_id: String,
    pub(crate) code: String,
    pub(crate) name: String,
    pub(crate) description: Option<String>,
    pub(crate) created_at: DateTime,
    pub(crate) created_by: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct GrantRecord {
    #[serde(rename = "_id")]
    pub(crate) id: String,
    pub(crate) download_id: String,
    pub(crate) tenant_id: String,
    pub(crate) organization_id: String,
    pub(crate) actor_id: String,
    pub(crate) document_id: String,
    pub(crate) version: i64,
    pub(crate) expires_at: DateTime,
    pub(crate) purge_at: DateTime,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct AuditRecord {
    #[serde(rename = "_id")]
    pub(crate) id: String,
    pub(crate) tenant_id: String,
    pub(crate) organization_id: String,
    pub(crate) document_id: String,
    pub(crate) version: Option<i64>,
    pub(crate) at: DateTime,
    pub(crate) actor_id: String,
    pub(crate) action: String,
    pub(crate) outcome: String,
    pub(crate) reason: Option<String>,
}

impl AuditRecord {
    pub(crate) fn new(
        scope: Scope,
        document_id: &str,
        version: Option<i64>,
        action: &str,
        outcome: &str,
        reason: Option<&str>,
    ) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            tenant_id: scope.tenant.to_string(),
            organization_id: scope.organization.to_string(),
            document_id: document_id.to_owned(),
            version,
            at: DateTime::now(),
            actor_id: scope.actor.to_string(),
            action: action.to_owned(),
            outcome: outcome.to_owned(),
            reason: reason.map(str::to_owned),
        }
    }
}

#[derive(Serialize)]
pub(crate) struct EntityView {
    pub(crate) kind: String,
    pub(crate) id: String,
    pub(crate) linked_at: String,
}

#[derive(Serialize)]
pub(crate) struct CurrentView {
    pub(crate) version: i64,
    pub(crate) file_name: String,
    pub(crate) media_type: String,
    pub(crate) size_bytes: i64,
    pub(crate) released_at: Option<String>,
    pub(crate) released_by: Option<String>,
    pub(crate) released_by_name: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct DocumentView {
    pub(crate) document_id: String,
    pub(crate) title: String,
    pub(crate) description: Option<String>,
    pub(crate) category: Option<String>,
    pub(crate) revision: i64,
    pub(crate) current: CurrentView,
    pub(crate) references: Vec<EntityView>,
    pub(crate) created_at: String,
    pub(crate) updated_at: String,
    /// The mail address a file from the assistant mailbox came from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) received_from: Option<String>,
    /// The document's tags, on reads.
    #[serde(skip_serializing_if = "nabs_record_tags::untagged")]
    pub(crate) tags: Option<Vec<String>>,
}

impl From<&DocumentRecord> for DocumentView {
    fn from(record: &DocumentRecord) -> Self {
        Self {
            document_id: record.id.clone(),
            title: record.title.clone(),
            description: record.description.clone(),
            category: record.category.clone(),
            revision: record.revision,
            current: CurrentView {
                version: record.current_version,
                file_name: record.current.file_name.clone(),
                media_type: record.current.media_type.clone(),
                size_bytes: record.current.size_bytes,
                released_at: record.current.released_at.map(rfc3339),
                released_by: record.current.released_by.clone(),
                released_by_name: record.current.released_by_name.clone(),
            },
            references: record
                .links
                .iter()
                .map(|link| EntityView {
                    kind: link.kind.clone(),
                    id: link.id.clone(),
                    linked_at: rfc3339(link.linked_at),
                })
                .collect(),
            created_at: rfc3339(record.created_at),
            updated_at: rfc3339(record.updated_at),
            received_from: record.received_from.clone(),
            tags: None,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct VersionView {
    pub(crate) document_id: String,
    pub(crate) version: i64,
    pub(crate) file_name: String,
    pub(crate) media_type: String,
    pub(crate) size_bytes: i64,
    pub(crate) sha256: String,
    pub(crate) released_at: String,
    pub(crate) released_by: String,
    pub(crate) released_by_name: Option<String>,
}

impl From<&VersionRecord> for VersionView {
    fn from(record: &VersionRecord) -> Self {
        Self {
            document_id: record.document_id.clone(),
            version: record.version,
            file_name: record.file_name.clone(),
            media_type: record.media_type.clone(),
            size_bytes: record.size_bytes,
            sha256: record.sha256.clone(),
            released_at: rfc3339(record.released_at),
            released_by: record.released_by.clone(),
            released_by_name: record.released_by_name.clone(),
        }
    }
}

#[derive(Serialize)]
pub(crate) struct CategoryView {
    pub(crate) code: String,
    pub(crate) name: String,
    pub(crate) description: Option<String>,
    pub(crate) created_at: String,
}

impl From<&CategoryRecord> for CategoryView {
    fn from(record: &CategoryRecord) -> Self {
        Self {
            code: record.code.clone(),
            name: record.name.clone(),
            description: record.description.clone(),
            created_at: rfc3339(record.created_at),
        }
    }
}

#[derive(Serialize)]
pub(crate) struct AuditView {
    pub(crate) at: String,
    pub(crate) actor_id: String,
    pub(crate) action: String,
    pub(crate) outcome: String,
    pub(crate) reason: Option<String>,
    pub(crate) version: Option<i64>,
}

impl From<&AuditRecord> for AuditView {
    fn from(record: &AuditRecord) -> Self {
        Self {
            at: rfc3339(record.at),
            actor_id: record.actor_id.clone(),
            action: record.action.clone(),
            outcome: record.outcome.clone(),
            reason: record.reason.clone(),
            version: record.version,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_categories_exist_in_every_scope() {
        let scope = Scope {
            tenant: Uuid::from_u128(1),
            organization: Uuid::from_u128(2),
            actor: Uuid::from_u128(3),
        };
        let drawing = built_in_category(scope, "drawing").unwrap();
        assert_eq!(drawing.name, "Drawing");
        assert_eq!(german_category_name(&drawing), Some("Zeichnung"));
        assert_eq!(drawing.organization_id, scope.organization.to_string());
        assert!(
            BUILT_IN_CATEGORIES
                .iter()
                .all(|(code, _, _)| valid_category_code(code))
        );
        assert!(built_in_category(scope, "invoice").is_none());
    }

    #[test]
    fn validates_user_visible_text() {
        assert_eq!(
            title("  Motor datasheet ").as_deref(),
            Ok("Motor datasheet")
        );
        assert!(title("").is_err());
        assert!(title("line\nbreak").is_err());
        assert!(title("\u{202e}spoof").is_err());
        assert!(description("two\nlines").is_ok());
        assert!(file_name("sheet.pdf").is_ok());
        assert!(file_name("../etc/passwd").is_err());
        assert!(file_name("..").is_err());
    }

    #[test]
    fn validates_identifiers() {
        assert!(valid_kind("article") && valid_kind("manufacturing-record"));
        assert!(!valid_kind("Article") && !valid_kind("1x") && !valid_kind(""));
        assert!(valid_category_code("datasheet") && !valid_category_code("Data sheet"));
    }

    #[test]
    fn search_terms_are_unique_lowercase_words() {
        let terms = search_terms("Motor M-48 datasheet", "Motor_48.pdf");
        assert_eq!(terms, ["motor", "m", "48", "datasheet", "pdf"]);
    }
}
