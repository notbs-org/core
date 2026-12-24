//! The mail with which a new person gets the link to set a password. It is not kept: whoever
//! reads the company's sent mail must not find a link that still works.
use crate::{
    assistant_mail::public_url,
    http::{App, Reply, conflict, fail, parse_json},
    mail,
};
use axum::{
    Extension,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use lettre::Address;
use nabs_identity::Scope;
use serde::Deserialize;
use std::str::FromStr;
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Invitation {
    to: String,
    /// The token Registry returned for this person.
    token: String,
}

fn text(link: &str) -> String {
    format!(
        "Hallo,\n\ndu hast einen Zugang zu Not Another Business System bekommen. Öffne diesen \
         Link und lege dein Passwort fest:\n\n{link}\n\nDer Link gilt einmal und sieben Tage \
         lang.\n\nYou have been given access to Not Another Business System. Open the link above \
         and choose your password. It works once, for seven days.\n"
    )
}

pub(crate) async fn send(
    State(app): State<App>,
    Extension(scope): Extension<Scope>,
    headers: HeaderMap,
    body: Bytes,
) -> Reply {
    let request: Invitation = parse_json(&headers, &body)?;
    let invalid = |detail| fail(StatusCode::UNPROCESSABLE_ENTITY, detail);
    let to = Address::from_str(&request.to).map_err(|_| invalid("Invalid recipient"))?;
    if request.token.len() != 64 || !request.token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid("Invalid invitation"));
    }
    let base = public_url().ok_or_else(|| conflict("This installation has no public address"))?;
    let company = app.mail.company(scope).await?;
    let mailbox = mail::choose(&company, Some(mail::Purpose::System))
        .ok_or_else(|| conflict("Every mailbox of this company is switched off"))?;
    let from = mailbox
        .sender()
        .ok_or_else(|| conflict("The mailbox has no sender address"))?;
    let message_id = format!("<{}@{}>", Uuid::new_v4().simple(), from.domain());
    let bytes = mail::compose(&mail::Outgoing {
        from: &mailbox.smtp.from,
        to: std::slice::from_ref(&request.to),
        subject: "Dein Zugang / Your access: Not Another Business System",
        text: &text(&format!("{base}/invitation#{}", request.token)),
        message_id: &message_id,
        in_reply_to: None,
        references: &[],
        date: &crate::mail_api::rfc2822(mongodb::bson::DateTime::now()),
        attachments: &[],
    });
    mail::send(&mailbox.smtp, from, vec![to], &bytes)
        .await
        .map_err(|error| {
            tracing::warn!(reason = error.text(), "An invitation mail failed");
            fail(
                StatusCode::BAD_GATEWAY,
                "The mail server did not take the mail",
            )
        })?;
    Ok(StatusCode::NO_CONTENT.into_response())
}
