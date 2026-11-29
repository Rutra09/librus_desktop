//! REST surface of the Librus messages module.
//!
//! The XML module under `/module` (see `endpoints.rs`) can list and read
//! messages, but it has no attachment download and no unread counter, and every
//! response is an XML blob we have to parse by hand. The web client the school
//! uses actually talks to a JSON API on the same host:
//!
//! * `GET /api/inbox/messages?page=1&limit=50`
//! * `GET /api/inbox/unreadMessagesCount`
//! * `GET /api/inbox/messages/{id}`           — body + attachments
//! * `GET /api/attachments/{att}/messages/{msg}` — raw bytes
//!
//! Authentication is the same `DZIENNIKSID` cookie the Synergia handshake
//! already produces, so switching over costs nothing extra.

use anyhow::{Context, Result};
use serde::Deserialize;

use super::models::{Message, MessageType};

const MESSAGES_API: &str = "https://wiadomosci.librus.pl/api";

/// One row of the inbox listing.
///
/// Every field is defaulted: the API has been seen to answer `null` for an
/// empty sender or topic, and one null used to fail the whole list.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InboxItem {
    #[serde(default)]
    message_id: String,
    #[serde(default)]
    sender_name: String,
    #[serde(default)]
    topic: String,
    #[serde(default)]
    send_date: String,
    #[serde(default)]
    read_date: Option<String>,
    #[serde(default)]
    is_any_file_attached: bool,
}

#[derive(Debug, Deserialize)]
struct Envelope<T> {
    data: T,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UnreadCounts {
    #[serde(default)]
    inbox: u32,
}

/// A file attached to a message.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Attachment {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub size: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MessageDetailRaw {
    message_id: String,
    sender_name: String,
    topic: String,
    #[serde(rename = "Message", default)]
    message: String,
    send_date: String,
    #[serde(default)]
    attachments: Vec<Attachment>,
}

/// A message with its decoded body and attachment list.
#[derive(Debug, Clone)]
pub struct MessageDetail {
    pub id: String,
    pub subject: String,
    pub sender_name: String,
    pub send_date: String,
    pub body: String,
    pub attachments: Vec<Attachment>,
}

fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(super::constants::SYNERGIA_USER_AGENT)
        .build()
        .unwrap_or_default()
}

/// GET a JSON endpoint and unwrap the `{"data": ...}` envelope.
async fn get_json<T: for<'de> Deserialize<'de>>(cookie: &str, path: &str) -> Result<T> {
    let url = format!("{}{}", MESSAGES_API, path);
    let response = http()
        .get(&url)
        .header("Cookie", cookie)
        .header("Accept", "application/json")
        .send()
        .await
        .with_context(|| format!("GET {url}"))?;

    let status = response.status();
    let body = response.text().await.unwrap_or_default();

    if !status.is_success() {
        anyhow::bail!("{} → HTTP {}: {}", url, status.as_u16(), body.chars().take(200).collect::<String>());
    }

    let envelope: Envelope<T> = serde_json::from_str(&body)
        .with_context(|| format!("{} → nieoczekiwany JSON: {}", url, body.chars().take(200).collect::<String>()))?;
    Ok(envelope.data)
}

/// How many inbox messages are unread. One cheap request — this is what the
/// tray badge and the title bar use, instead of downloading the whole inbox.
pub async fn unread_count(cookie: &str) -> Result<u32> {
    let counts: UnreadCounts = get_json(cookie, "/inbox/unreadMessagesCount").await?;
    Ok(counts.inbox)
}

/// Inbox listing, newest first as returned by the server.
pub async fn inbox(cookie: &str, limit: u32) -> Result<Vec<Message>> {
    let items: Vec<InboxItem> = get_json(cookie, &format!("/inbox/messages?page=1&limit={}", limit)).await?;

    Ok(items
        .into_iter()
        .filter_map(|item| {
            let id = item.message_id.parse::<i64>().ok()?;
            Some(Message {
                id,
                subject: item.topic,
                body: None,
                sender_name: item.sender_name,
                send_date: item.send_date,
                read_date: item.read_date.filter(|d| !d.trim().is_empty()),
                has_attachments: item.is_any_file_attached,
                message_type: MessageType::Received,
            })
        })
        .collect())
}

/// Full message: decoded body plus the attachment list.
pub async fn detail(cookie: &str, message_id: i64) -> Result<MessageDetail> {
    let raw: MessageDetailRaw = get_json(cookie, &format!("/inbox/messages/{}", message_id)).await?;

    Ok(MessageDetail {
        id: raw.message_id,
        subject: raw.topic,
        sender_name: raw.sender_name,
        send_date: raw.send_date,
        body: decode_body(&raw.message),
        attachments: raw.attachments,
    })
}

/// Attachment bytes. The filename is not in the response headers reliably, so
/// callers keep the name from [`Attachment`].
pub async fn download(cookie: &str, attachment_id: &str, message_id: &str) -> Result<Vec<u8>> {
    let url = format!(
        "{}/attachments/{}/messages/{}",
        MESSAGES_API, attachment_id, message_id
    );
    let response = http()
        .get(&url)
        .header("Cookie", cookie)
        .send()
        .await
        .with_context(|| format!("GET {url}"))?;

    let status = response.status();
    if !status.is_success() {
        anyhow::bail!("załącznik: HTTP {}", status.as_u16());
    }

    Ok(response.bytes().await?.to_vec())
}

/// Decode the base64 payload of a message and flatten its HTML.
fn decode_body(base64_content: &str) -> String {
    use base64::{engine::general_purpose, Engine as _};

    let trimmed = base64_content.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    let Ok(bytes) = general_purpose::STANDARD.decode(trimmed) else {
        // Not base64 after all — treat it as plain text.
        return html_to_text(trimmed);
    };

    // Librus is UTF-8 today, but older messages come out of Windows-1250.
    let (utf8, _, malformed) = encoding_rs::UTF_8.decode(&bytes);
    let text = if malformed {
        encoding_rs::WINDOWS_1250.decode(&bytes).0.into_owned()
    } else {
        utf8.into_owned()
    };

    html_to_text(&text)
}

/// Turn the message HTML into readable text.
///
/// Deliberately a scanner rather than a parser: the payload is a few paragraphs
/// of teacher prose with `<br>` and the occasional `<a>`, and a full HTML parse
/// here would be more code than the rest of this module.
pub fn html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut in_tag = false;
    let mut chars = html.chars().peekable();

    while let Some(c) = chars.next() {
        match c {
            '<' => {
                // <br>, </p>, </div> are line breaks; every other tag is dropped.
                let mut tag = String::new();
                for t in chars.by_ref() {
                    if t == '>' {
                        break;
                    }
                    tag.push(t);
                }
                let name = tag.trim_start_matches('/').trim().to_ascii_lowercase();
                if name.starts_with("br") || name.starts_with("p") || name.starts_with("div") || name.starts_with("tr") {
                    out.push('\n');
                }
                in_tag = false;
            }
            '>' => in_tag = false,
            '&' => {
                let mut entity = String::new();
                while let Some(&n) = chars.peek() {
                    if n == ';' || entity.len() > 8 {
                        break;
                    }
                    entity.push(n);
                    chars.next();
                }
                if chars.peek() == Some(&';') {
                    chars.next();
                }
                out.push_str(match entity.as_str() {
                    "nbsp" => " ",
                    "lt" => "<",
                    "gt" => ">",
                    "quot" => "\"",
                    "apos" => "'",
                    "amp" => "&",
                    _ => "",
                });
            }
            _ => {
                if !in_tag {
                    out.push(c);
                }
            }
        }
    }

    // Collapse the runs of blank lines that tag stripping leaves behind.
    let mut cleaned = String::with_capacity(out.len());
    let mut blank_run = 0;
    for line in out.lines() {
        let line = line.trim_end();
        if line.trim().is_empty() {
            blank_run += 1;
            if blank_run > 1 {
                continue;
            }
        } else {
            blank_run = 0;
        }
        cleaned.push_str(line);
        cleaned.push('\n');
    }

    cleaned.trim().to_string()
}
