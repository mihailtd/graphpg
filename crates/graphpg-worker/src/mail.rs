//! Emails of workflows, sent over SMTP.

use crate::config::SmtpConnection;
use crate::workflow::StepError;
use base64::prelude::{Engine, BASE64_STANDARD};
use lettre::message::header::ContentType;
use lettre::message::{Attachment, Mailbox, Mailboxes, MultiPart, SinglePart};
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(30);

/// What the expressions and templates of the step made.
pub struct Email {
    pub to: Value,
    pub cc: Value,
    pub reply_to: Value,
    pub subject: String,
    pub text: Option<String>,
    pub html: Option<String>,
    pub attachments: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    name: String,
    content: Value,
    #[serde(default)]
    base64: bool,
    #[serde(default, rename = "type")]
    kind: Option<String>,
}

type Transport = AsyncSmtpTransport<Tokio1Executor>;

fn transport(connection: &SmtpConnection) -> Result<Transport, String> {
    // The error could repeat the URL, which has the password
    Transport::from_url(&connection.url)
        .map(|builder| builder.timeout(Some(TIMEOUT)).build())
        .map_err(|_| "must be like smtps://user:password@host:465".into())
}

/// What is wrong with the connection, starting with the name of the field.
pub fn check(connection: &SmtpConnection) -> Result<(), String> {
    transport(connection).map_err(|err| format!(".url {err}"))?;
    connection
        .from
        .parse::<Mailbox>()
        .map_err(|err| format!(".from is not an address: {err}"))?;
    Ok(())
}

/// The addresses in a text or a list of texts.
fn addresses(field: &str, value: Value) -> Result<Vec<Mailbox>, StepError> {
    let values = match value {
        Value::Null => Vec::new(),
        Value::Array(values) => values,
        value => vec![value],
    };
    let mut all = Vec::new();
    for value in values {
        let mailboxes = value
            .as_str()
            .ok_or("it is not a text".to_string())
            .and_then(|text| text.parse::<Mailboxes>().map_err(|err| err.to_string()))
            .map_err(|err| {
                StepError::abort(
                    format!("`{field}` has something that is not an address"),
                    format!("{value}: {err}"),
                )
            })?;
        all.extend(mailboxes);
    }
    Ok(all)
}

/// Everyone the email goes to, without their names.
pub(crate) fn recipients(email: &Email) -> Result<Vec<String>, StepError> {
    let mut all = addresses("to", email.to.clone())?;
    all.extend(addresses("cc", email.cc.clone())?);
    Ok(all.into_iter().map(|m| m.email.to_string()).collect())
}

fn file(file: File) -> Result<SinglePart, StepError> {
    let invalid = |err: String| StepError::abort("an attachment is not valid", err);
    let content = match (file.content, file.base64) {
        (Value::String(text), true) => BASE64_STANDARD
            .decode(text)
            .map_err(|err| invalid(format!("{}: {err}", file.name)))?,
        (Value::String(text), false) => text.into_bytes(),
        (value, _) => value.to_string().into_bytes(),
    };
    let kind = file.kind.as_deref().unwrap_or("application/octet-stream");
    let kind = ContentType::parse(kind).map_err(|err| invalid(format!("{}: {err}", file.name)))?;
    Ok(Attachment::new(file.name).body(content, kind))
}

/// `id` makes the Message-ID, by which mail servers can know an email that is sent again.
fn message(from: &str, id: &str, email: Email) -> Result<Message, StepError> {
    let from: Mailbox = from
        .parse()
        .map_err(|err| StepError::abort("the sender is not an address", err))?;
    let mut builder = Message::builder()
        .message_id(Some(format!("<{id}@{}>", from.email.domain())))
        .from(from)
        .date_now()
        // A line break would start another header
        .subject(
            email
                .subject
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" "),
        );
    let to = addresses("to", email.to)?;
    if to.is_empty() {
        return Err(StepError::abort("`to` has no address", ""));
    }
    for mailbox in to {
        builder = builder.to(mailbox);
    }
    for mailbox in addresses("cc", email.cc)? {
        builder = builder.cc(mailbox);
    }
    for mailbox in addresses("reply_to", email.reply_to)? {
        builder = builder.reply_to(mailbox);
    }

    let files: Vec<File> = match email.attachments {
        Value::Null => Vec::new(),
        files => serde_json::from_value(files).map_err(|err| {
            StepError::abort("`attachments` is not a list of `{name, content}`", err)
        })?,
    };
    let files = files.into_iter().map(file).collect::<Result<Vec<_>, _>>()?;
    let invalid = |err| StepError::abort("the email is not valid", err);
    if files.is_empty() {
        match (email.text, email.html) {
            (Some(text), Some(html)) => {
                builder.multipart(MultiPart::alternative_plain_html(text, html))
            }
            (None, Some(html)) => builder.singlepart(SinglePart::html(html)),
            (text, None) => builder.singlepart(SinglePart::plain(text.unwrap_or_default())),
        }
        .map_err(invalid)
    } else {
        let mixed = match (email.text, email.html) {
            (Some(text), Some(html)) => {
                MultiPart::mixed().multipart(MultiPart::alternative_plain_html(text, html))
            }
            (None, Some(html)) => MultiPart::mixed().singlepart(SinglePart::html(html)),
            (text, None) => {
                MultiPart::mixed().singlepart(SinglePart::plain(text.unwrap_or_default()))
            }
        };
        builder
            .multipart(files.into_iter().fold(mixed, MultiPart::singlepart))
            .map_err(invalid)
    }
}

pub(crate) async fn send(
    connection: &SmtpConnection,
    id: &str,
    email: Email,
) -> Result<Value, StepError> {
    let message = message(&connection.from, id, email)?;
    let recipients = message.envelope().to().len();
    transport(connection)
        .map_err(|err| StepError::abort("the mail server is not configured correctly", err))?
        .send(message)
        .await
        .map_err(|err| {
            if err.is_permanent() {
                StepError::abort("the mail server refused the email", err)
            } else {
                StepError::retry("the email could not be sent", err)
            }
        })?;
    Ok(
        json!({ "message_id": format!("<{id}@{}>", domain(&connection.from)), "recipients": recipients }),
    )
}

fn domain(from: &str) -> String {
    from.parse::<Mailbox>()
        .map(|from| from.email.domain().to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn email(to: Value) -> Email {
        Email {
            to,
            cc: Value::Null,
            reply_to: Value::Null,
            subject: "Your order\r\nBcc: eve@example.com".into(),
            text: Some("Hello".into()),
            html: Some("<p>Hello</p>".into()),
            attachments: json!([{"name": "a.txt", "content": "aGk=", "base64": true, "type": "text/plain"}]),
        }
    }

    #[test]
    fn makes_messages() {
        let made = message(
            "Shop <shop@example.com>",
            "job.mail",
            email(json!([
                "Ann <ann@example.com>, bob@example.com",
                "cy@example.com"
            ])),
        );
        let Ok(made) = made else { panic!("a message") };
        assert_eq!(made.envelope().to().len(), 3);
        let text = String::from_utf8(made.formatted()).unwrap();
        assert!(
            text.contains("Message-ID: <job.mail@example.com>"),
            "{text}"
        );
        assert!(text.contains("Subject: Your order Bcc: eve@example.com\r\n"));
        assert!(!text.contains("\r\nBcc:"));
        assert!(text.contains("filename=\"a.txt\""));
        for to in [json!([]), json!(null), json!("nobody"), json!([1])] {
            assert!(message("shop@example.com", "x", email(to)).is_err());
        }
    }

    #[test]
    fn checks_connections_without_repeating_the_password() {
        let connection = |url: &str, from: &str| SmtpConnection {
            url: url.into(),
            from: from.into(),
            access: None,
        };
        assert_eq!(
            check(&connection("smtps://user:pw@mail.test:465", "a@b.test")),
            Ok(())
        );
        let err = check(&connection("http://user:pw@mail.test", "a@b.test")).unwrap_err();
        assert!(!err.contains("pw@"), "{err}");
        assert!(check(&connection("smtp://mail.test", "nobody")).is_err());
    }
}
