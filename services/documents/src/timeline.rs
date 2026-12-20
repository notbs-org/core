//! The mail and the documents at one record as timeline entries: what came in and went out
//! about it, with its attachments, and the documents linked to it (with
//! `documents.document.read`, and only those whose every linked record the caller may read, as
//! in the directory). Read from the stored mail and documents; nothing is written.
use crate::{
    http::{App, Reply, db_error, invalid, json, require},
    mail_api::{INBOUND, MailRecord, scoped},
    mail_match,
    model::{DocumentRecord, Entity, rfc3339},
    owners::Verdict,
};
use axum::{
    extract::{Extension, Path, Query, State},
    http::{HeaderMap, StatusCode},
};
use futures_util::TryStreamExt;
use mongodb::bson::doc;
use nabs_identity::Scope;
use nabs_record_file::{Attachment, Entry, RecordRef, Severity, Source, Timeline};
use serde::Deserialize;
use std::{collections::HashMap, time::Duration};
use uuid::Uuid;

/// Documents linked to one record that its timeline shows at most.
const MAX_DOCUMENTS: i64 = 100;

/// Enough for a long-running order; older mail stays in the mailbox.
const MAX_MAIL: i64 = 100;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TimelineQuery {
    /// The record's number, e.g. SO-00000012: also mail naming it before it was tied to it.
    number: Option<String>,
}

pub(crate) async fn timeline(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    headers: HeaderMap,
    Path((kind, id)): Path<(String, String)>,
    Query(query): Query<TimelineQuery>,
) -> Reply {
    let entity = Entity {
        kind,
        id: Uuid::try_parse(&id).map_err(|_| invalid("id must be a UUID"))?,
    };
    entity.validate().map_err(invalid)?;
    let key = entity.key();
    let mut keys = vec![key.clone()];
    if let Some(number) = query.number.as_deref() {
        let number = number.trim().to_ascii_uppercase();
        // Anything but one of our numbers for this kind (e.g. an order from before numbering)
        // adds nothing.
        if let [(kind, found)] = mail_match::numbers(&number).as_slice()
            && *found == number
            && *kind == entity.kind
        {
            keys.push(mail_match::number_key(kind, found));
        }
    }
    let mut filter = scoped(scope.tenant, scope.organization);
    filter.insert("reference_keys", doc! { "$in": keys });
    filter.insert("work.state", doc! { "$ne": "deleted" });
    let mail: Vec<MailRecord> = app
        .mail
        .messages
        .find(filter)
        .projection(crate::mail_search::without_search())
        .sort(doc! { "created_at": -1, "_id": -1 })
        .limit(MAX_MAIL)
        .max_time(Duration::from_secs(5))
        .await
        .map_err(db_error)?
        .try_collect()
        .await
        .map_err(db_error)?;
    let record = RecordRef::new(&entity.kind, entity.id, query.number.as_deref());
    let mut timeline = Timeline::new(record.clone());
    timeline.entries = mail
        .iter()
        .filter_map(|mail| entry(mail, &record))
        .collect();
    documents(&app, &headers, scope, &key, &mut timeline).await?;
    Ok(json(StatusCode::OK, &timeline.finish()))
}

/// Adds the documents linked to the record the caller may read; without
/// `documents.document.read`, or when an owner cannot answer, the part is `incomplete`.
async fn documents(
    app: &App,
    headers: &HeaderMap,
    scope: Scope,
    key: &str,
    timeline: &mut Timeline,
) -> Reply<()> {
    if require(app, headers, "documents.document.read").is_err() {
        timeline.missing("documents");
        return Ok(());
    }
    let mut filter = crate::model::scoped(scope);
    filter.insert("link_keys", key);
    let found = app
        .store
        .list_documents(filter, doc! { "created_at": -1, "_id": -1 }, MAX_DOCUMENTS)
        .await
        .map_err(db_error)?;
    let mut verdicts: HashMap<String, Verdict> = HashMap::new();
    'documents: for record in &found {
        let Some(references) = record.references() else {
            continue;
        };
        for entity in references {
            let verdict = match verdicts.get(&entity.key()) {
                Some(verdict) => *verdict,
                None => {
                    let verdict = app.owners.authorize(headers, scope, &entity).await;
                    verdicts.insert(entity.key(), verdict);
                    verdict
                }
            };
            match verdict {
                Verdict::Allowed => {}
                Verdict::Hidden => continue 'documents,
                Verdict::Unavailable => {
                    timeline.missing("documents");
                    continue 'documents;
                }
            }
        }
        timeline
            .entries
            .extend(document_entries(record, key, &timeline.record));
    }
    Ok(())
}

/// A linked document: when it was added to the record, and its latest version when that came
/// later. The entry's own record is the document.
fn document_entries(document: &DocumentRecord, key: &str, about: &RecordRef) -> Vec<Entry> {
    let Ok(id) = Uuid::try_parse(&document.id) else {
        return Vec::new();
    };
    let Some(link) = document
        .links
        .iter()
        .find(|link| format!("{}:{}", link.kind, link.id) == key)
    else {
        return Vec::new();
    };
    let record = RecordRef::new("document", id, None);
    let current = &document.current;
    let attachment = Attachment {
        name: current.file_name.clone(),
        media_type: current.media_type.clone(),
        // Downloads go through a grant for the version (documents.version.read).
        href: None,
        document_id: Some(id),
    };
    let with_details = |entry: Entry| {
        let entry = entry
            .param("title", &document.title)
            .param("file_name", &current.file_name)
            .param("version", document.current_version.to_string())
            .refer(about.clone())
            .attach(attachment.clone());
        match &document.category {
            Some(category) => entry.param("category", category),
            None => entry,
        }
    };
    let mut entries = vec![with_details(
        Entry::new(
            &record,
            "linked",
            &rfc3339(link.linked_at),
            Source::Document,
            "document.linked",
            format!("Document added: {}", document.title),
        )
        .by(Some(&link.linked_by), None),
    )];
    if let Some(released) = current.released_at.filter(|at| *at > link.linked_at)
        && document.current_version > 1
    {
        entries.push(with_details(
            Entry::new(
                &record,
                &format!("version:{}", document.current_version),
                &rfc3339(released),
                Source::Document,
                "document.revised",
                format!(
                    "Document revised: {} (version {})",
                    document.title, document.current_version
                ),
            )
            .by(
                current.released_by.as_deref(),
                current.released_by_name.as_deref(),
            ),
        ));
    }
    entries
}

/// One mail as an entry of the record's timeline; the entry's own record is the mail.
fn entry(mail: &MailRecord, about: &RecordRef) -> Option<Entry> {
    let id = Uuid::try_parse(&mail.id).ok()?;
    let record = RecordRef::new("mail", id, None);
    let inbound = mail.direction == INBOUND;
    let (fact, at, key, text, severity) = if inbound {
        (
            "received",
            rfc3339(mail.created_at),
            "mail.received",
            format!("Mail from {}: {}", mail.from, mail.subject),
            Severity::Info,
        )
    } else if mail.state == "failed" {
        (
            "failed",
            rfc3339(mail.updated_at),
            "mail.failed",
            format!(
                "Mail to {} could not be sent: {}",
                mail.to.join(", "),
                mail.subject
            ),
            Severity::Problem,
        )
    } else {
        (
            "sent",
            rfc3339(mail.sent_at.unwrap_or(mail.created_at)),
            "mail.sent",
            format!("Mail to {}: {}", mail.to.join(", "), mail.subject),
            Severity::Info,
        )
    };
    let mut entry = Entry::new(&record, fact, &at, Source::Mail, key, text)
        .param("from", &mail.from)
        .param("to", mail.to.join(", "))
        .param("subject", &mail.subject)
        .refer(about.clone())
        .severity(severity);
    if !inbound {
        entry = entry.by(mail.actor_id.as_deref(), None);
    }
    for (index, attachment) in mail.attachments.iter().enumerate() {
        if attachment.status.as_deref() == Some("skipped") {
            continue;
        }
        entry = entry.attach(Attachment {
            name: attachment.file_name.clone(),
            media_type: attachment.media_type.clone(),
            href: Some(format!("/v1/documents/mail/{id}/attachments/{index}")),
            document_id: attachment
                .document_id
                .as_deref()
                .and_then(|id| Uuid::try_parse(id).ok()),
        });
    }
    Some(entry)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mongodb::bson::{self, DateTime};

    fn mail(direction: &str, state: &str) -> MailRecord {
        bson::from_document(doc! {
            "_id": Uuid::from_u128(1).to_string(),
            "tenant_id": Uuid::from_u128(2).to_string(),
            "organization_id": Uuid::from_u128(3).to_string(),
            "direction": direction, "message_id": "m1@example.test", "state": state,
            "from": "buyer@example.test", "to": ["sales@example.test"],
            "addresses": ["buyer@example.test", "sales@example.test"],
            "subject": "Order 4711",
            "attachments": [
                {"file_name": "order.pdf", "media_type": "application/pdf", "size_bytes": 10_i64,
                 "status": "accepted"},
                {"file_name": "tool.exe", "media_type": "application/octet-stream",
                 "size_bytes": 10_i64, "status": "skipped"},
            ],
            "storage_key": "k", "size_bytes": 10_i64, "sha256": "x", "attempts": 0,
            "created_at": DateTime::from_millis(0), "updated_at": DateTime::from_millis(0),
        })
        .unwrap()
    }

    #[test]
    fn received_mail_is_a_mail_entry_with_its_kept_attachments() {
        let order = RecordRef::new("sales-order", Uuid::from_u128(9), Some("SO-00000012"));
        let entry = entry(&mail(INBOUND, "received"), &order).unwrap();
        assert_eq!(entry.source, Source::Mail);
        assert_eq!(entry.title.key, "mail.received");
        assert_eq!(entry.refs, vec![order.clone()]);
        assert_eq!(
            entry.attachments.len(),
            1,
            "skipped attachments are not offered"
        );
        assert_eq!(
            entry.attachments[0].href.as_deref(),
            Some("/v1/documents/mail/00000000-0000-0000-0000-000000000001/attachments/0")
        );
        let failed = super::entry(&mail("outbound", "failed"), &order).unwrap();
        assert_eq!(failed.severity, Severity::Problem);
    }

    #[test]
    fn a_linked_document_is_a_document_entry_and_a_later_version_another() {
        let order = RecordRef::new("sales-order", Uuid::from_u128(9), Some("SO-00000012"));
        let key = format!("sales-order:{}", Uuid::from_u128(9));
        let document: DocumentRecord = bson::from_document(doc! {
            "_id": Uuid::from_u128(4).to_string(),
            "tenant_id": Uuid::from_u128(2).to_string(),
            "organization_id": Uuid::from_u128(3).to_string(),
            "title": "Signed order", "title_key": "signed order", "search_terms": [],
            "description": null, "category": "drawing", "revision": 3, "current_version": 2,
            "current": {"file_name": "order.pdf", "media_type": "application/pdf",
                        "size_bytes": 10_i64, "released_at": DateTime::from_millis(5_000),
                        "released_by": "u2", "released_by_name": "Synthetic Person"},
            "links": [{"kind": "sales-order", "id": Uuid::from_u128(9).to_string(),
                       "linked_at": DateTime::from_millis(1_000), "linked_by": "u1"}],
            "link_keys": [&key],
            "created_at": DateTime::from_millis(0), "created_by": "u1",
            "updated_at": DateTime::from_millis(5_000), "updated_by": "u2",
        })
        .unwrap();
        let entries = document_entries(&document, &key, &order);
        let keys: Vec<&str> = entries.iter().map(|e| e.title.key.as_str()).collect();
        assert_eq!(keys, ["document.linked", "document.revised"]);
        assert!(entries.iter().all(|e| e.source == Source::Document));
        assert_eq!(entries[0].record.kind, "document");
        assert_eq!(entries[0].refs, vec![order.clone()]);
        assert_eq!(
            entries[0].attachments[0].document_id,
            Some(Uuid::from_u128(4))
        );
        assert_eq!(entries[0].title.params["category"], "drawing");
        assert_eq!(
            entries[1].actor.as_ref().and_then(|a| a.name.as_deref()),
            Some("Synthetic Person")
        );
        assert!(document_entries(&document, "sales-order:other", &order).is_empty());
    }
}
