//! SMTP email delivery service implementation powered by `lettre`.
//!
//! ### Connection Pooling & Transport Reuse
//!
//! `LettreSMTPService` maintains a single, persistent [`lettre::AsyncSmtpTransport`] instance.
//! All email dispatches reuse this underlying transport connection pool rather than opening a new TCP/TLS socket on every send operation.
//!
//! ### Attachments
//!
//! [`EmailAttachment`] entries are sent as `multipart/mixed`: the
//! text/HTML body first, then each file with `Content-Disposition: attachment`. An invalid
//! MIME type, more than 50 attachments, or a total raw size over 25 MiB is rejected before
//! connecting to the relay; base64 encoding adds about a third on the wire.

use std::{env, time::Duration};

use lettre::{
    AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor,
    message::{
        Mailbox, MultiPart, SinglePart,
        header::{ContentDisposition, ContentType},
    },
    transport::smtp::authentication::Credentials,
};
use secrecy::{ExposeSecret, SecretString};
use tracing::{info, warn};

use crate::{
    NotifyError,
    traits::{EmailMessage, EmailService},
};

/// Total raw attachment bytes accepted in one message. Binary parts are
/// base64-encoded, which adds about a third on the wire, so callers with a strict
/// relay message-size limit should cap lower.
const MAX_ATTACHMENT_BYTES: usize = 25 * 1024 * 1024;

/// Maximum number of attachments accepted in one message. Common providers cap
/// this in the low tens; 50 bounds MIME part count without getting in the way of
/// normal transactional mail.
const MAX_ATTACHMENT_COUNT: usize = 50;

/// SMTP email delivery service implementation using `lettre`.
///
/// Wraps a persistent StartTLS-relayed [`AsyncSmtpTransport`] pool, the default `From` sender,
/// and an optional `Reply-To` header.
/// Reuses transport connections across all send operations.
///
/// Attachments are wrapped in `multipart/mixed`; the body becomes a nested
/// `multipart/alternative` when a plaintext fallback is present.
pub struct LettreSMTPService {
    transport: AsyncSmtpTransport<Tokio1Executor>,
    from: String,
    reply_to: Option<Mailbox>,
}

impl LettreSMTPService {
    /// Constructs a [`LettreSMTPService`] instance by reading environment variables:
    /// - `SMTP_HOST` (e.g. `"smtp.mailgun.org"`)
    /// - `SMTP_PORT` (e.g. `587`)
    /// - `SMTP_USER` (e.g. `"postmaster@mg.example.com"`)
    /// - `SMTP_PASS` (sensitive, wrapped in [`SecretString`])
    /// - `FROM_EMAIL` (e.g. `"noreply@example.com"`), optionally paired with
    ///   `FROM_NAME` (rendered as `"Name <email>"`)
    /// - `REPLY_TO_EMAIL` (optional; sets the `Reply-To` header on outgoing mail)
    ///
    /// Performs an active SMTP handshake test during initialization to verify network reachability and authentication credentials.
    /// The handshake is bounded at 5s so a relay that accepts TCP and stalls cannot hold boot
    /// (lettre's own timeout is 60s per command).
    ///
    /// # Errors
    ///
    /// Returns [`NotifyError::Configuration`] if environment variables are missing, invalid, if the
    /// relay does not answer within 5s, or if the SMTP connection test fails.
    ///
    /// # Examples
    ///
    /// The service reads the SMTP configuration from the environment, then sends an
    /// HTML message with a PDF attached:
    ///
    /// ```rust,no_run
    /// use scyph_notify::{EmailAttachment, EmailMessage, EmailService, LettreSMTPService};
    ///
    /// # #[tokio::main]
    /// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let service = LettreSMTPService::from_env().await?;
    ///
    /// let msg = EmailMessage {
    ///     to: vec!["client@example.com".into()],
    ///     subject: "Your invoice".into(),
    ///     html: "<p>Your invoice is attached.</p>".into(),
    ///     text: Some("Your invoice is attached.".into()),
    ///     attachments: vec![EmailAttachment {
    ///         filename: "invoice-1234.pdf".into(),
    ///         content_type: "application/pdf".into(),
    ///         data: tokio::fs::read("invoice-1234.pdf").await?,
    ///     }],
    /// };
    ///
    /// service.send(msg).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn from_env() -> Result<Self, NotifyError> {
        let host = env::var("SMTP_HOST")
            .map_err(|_| NotifyError::Configuration("SMTP_HOST must be set".into()))?;
        let port: u16 = env::var("SMTP_PORT")
            .map_err(|_| NotifyError::Configuration("SMTP_PORT must be set".into()))?
            .parse()
            .map_err(|e| {
                NotifyError::Configuration(format!("SMTP_PORT must be a valid u16: {e}"))
            })?;
        let username = env::var("SMTP_USER")
            .map_err(|_| NotifyError::Configuration("SMTP_USER must be set".into()))?;
        let password = SecretString::from(
            env::var("SMTP_PASS")
                .map_err(|_| NotifyError::Configuration("SMTP_PASS must be set".into()))?,
        );
        let email = env::var("FROM_EMAIL")
            .map_err(|_| NotifyError::Configuration("FROM_EMAIL must be set".into()))?;
        let from = match env::var("FROM_NAME") {
            Ok(name) if !name.trim().is_empty() => format!("{name} <{email}>"),
            _ => email,
        };
        let reply_to = match env::var("REPLY_TO_EMAIL") {
            Ok(addr) if !addr.trim().is_empty() => Some(addr.parse::<Mailbox>()?),
            _ => None,
        };

        let creds = Credentials::new(username, password.expose_secret().to_string());
        let transport = AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&host)?
            .port(port)
            .credentials(creds)
            .build();

        // Bounded like the health probe: lettre's only timeout is 60s per command, so a
        // relay that accepts TCP and then stalls mid-handshake would hold boot for a minute.
        let connected =
            match tokio::time::timeout(Duration::from_secs(5), transport.test_connection()).await {
                Ok(Ok(connected)) => connected,
                Ok(Err(e)) => return Err(e.into()),
                Err(_) => {
                    return Err(NotifyError::Configuration(format!(
                        "SMTP server at {host}:{port} did not answer within 5s"
                    )));
                }
            };

        if !connected {
            return Err(NotifyError::Configuration(
                "SMTP server returned negative response during connection test".into(),
            ));
        }

        Ok(Self {
            transport,
            from,
            reply_to,
        })
    }

    /// Exposes a reference to the inner persistent [`AsyncSmtpTransport`].
    pub fn transport(&self) -> &AsyncSmtpTransport<Tokio1Executor> {
        &self.transport
    }

    /// Builds one MIME message for a single recipient.
    ///
    /// Attachments wrap the body in `multipart/mixed`: the text/HTML alternative
    /// (or the HTML part alone) first, then one part per attachment. An invalid
    /// attachment MIME type, more than [`MAX_ATTACHMENT_COUNT`] attachments, or a
    /// total raw attachment size over [`MAX_ATTACHMENT_BYTES`] is rejected before
    /// anything is sent.
    fn build_message(
        &self,
        from: &Mailbox,
        to: Mailbox,
        msg: &EmailMessage,
    ) -> Result<Message, NotifyError> {
        if msg.attachments.len() > MAX_ATTACHMENT_COUNT {
            return Err(NotifyError::Internal(format!(
                "Message has {} attachments, over the {MAX_ATTACHMENT_COUNT}-attachment limit",
                msg.attachments.len()
            )));
        }

        let attachment_bytes = msg.attachments.iter().fold(0usize, |total, attachment| {
            total.saturating_add(attachment.data.len())
        });
        if attachment_bytes > MAX_ATTACHMENT_BYTES {
            return Err(NotifyError::Internal(format!(
                "Attachments total {attachment_bytes} bytes, over the {} MiB limit",
                MAX_ATTACHMENT_BYTES / (1024 * 1024)
            )));
        }

        let builder = Message::builder()
            .from(from.clone())
            .to(to)
            .subject(&msg.subject);
        let builder = match &self.reply_to {
            Some(reply_to) => builder.reply_to(reply_to.clone()),
            None => builder,
        };

        let html = SinglePart::builder()
            .header(ContentType::TEXT_HTML)
            .body(msg.html.clone());
        let text = msg.text.as_ref().map(|text| {
            SinglePart::builder()
                .header(ContentType::TEXT_PLAIN)
                .body(text.clone())
        });

        if msg.attachments.is_empty() {
            return Ok(match text {
                Some(text) => {
                    builder.multipart(MultiPart::alternative().singlepart(text).singlepart(html))?
                }
                None => builder.singlepart(html)?,
            });
        }

        let mut mixed = match text {
            Some(text) => MultiPart::mixed()
                .multipart(MultiPart::alternative().singlepart(text).singlepart(html)),
            None => MultiPart::mixed().singlepart(html),
        };
        for attachment in &msg.attachments {
            let content_type = ContentType::parse(&attachment.content_type).map_err(|e| {
                NotifyError::Internal(format!(
                    "Invalid attachment MIME type '{}': {e}",
                    attachment.content_type
                ))
            })?;
            mixed = mixed.singlepart(
                SinglePart::builder()
                    .header(content_type)
                    .header(ContentDisposition::attachment(&attachment.filename))
                    .body(attachment.data.clone()),
            );
        }

        Ok(builder.multipart(mixed)?)
    }
}

impl EmailService for LettreSMTPService {
    /// Sends an [`EmailMessage`] asynchronously to all listed recipients using the shared transport pool.
    ///
    /// Automatically builds a `multipart/alternative` email payload containing both HTML and plaintext bodies
    /// if `msg.text` is present; otherwise builds a `text/html` singlepart email. Messages with attachments
    /// are wrapped in `multipart/mixed`; invalid MIME types, more than 50 attachments, and a total raw size
    /// over 25 MiB are rejected before delivery (base64 adds about a third on the wire).
    /// Attempts delivery to each recipient in `msg.to`, logging per-recipient outcomes and capturing errors.
    ///
    /// # Errors
    ///
    /// Returns [`NotifyError`] if building the `lettre::Message` fails, if sender configuration is invalid,
    /// an attachment MIME type is invalid, the attachments are too large or too numerous, or if delivery to
    /// all recipients fails.
    async fn send(&self, msg: EmailMessage) -> Result<(), NotifyError> {
        let from_mailbox: Mailbox = self.from.parse()?;
        let mut errors = Vec::new();

        for recipient in &msg.to {
            let to_mailbox = match recipient.parse() {
                Ok(addr) => addr,
                Err(e) => {
                    warn!(recipient = %recipient, error = %e, "Invalid recipient email address format");
                    errors.push(format!("Invalid address '{recipient}': {e}"));
                    continue;
                }
            };

            let email = self.build_message(&from_mailbox, to_mailbox, &msg)?;

            match self.transport.send(email).await {
                Ok(_) => {
                    info!(recipient = %recipient, subject = %msg.subject, "Email sent successfully");
                }
                Err(e) => {
                    warn!(recipient = %recipient, subject = %msg.subject, error = %e, "Failed to send email to recipient");
                    errors.push(format!("Failed to send to '{recipient}': {e}"));
                }
            }
        }

        if !errors.is_empty() && errors.len() == msg.to.len() {
            return Err(NotifyError::Internal(format!(
                "Failed to deliver email to all recipients: {}",
                errors.join("; ")
            )));
        } else if !errors.is_empty() {
            warn!(
                subject = %msg.subject,
                "Email delivered with partial failures ({}/{} failed): {}",
                errors.len(),
                msg.to.len(),
                errors.join("; ")
            );
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[cfg(feature = "health")]
    use scyph_health::{HealthRegistry, Status};

    /// The boot handshake must fail fast: lettre's only timeout is 60s per command, so
    /// without a bound a stalled relay holds startup open for a minute.
    #[tokio::test]
    async fn from_env_handshake_is_bounded_when_relay_stalls() {
        let addr = scyph_test_support::spawn_hung_server().await;

        // Safe: this test binary never reads or writes SMTP_*/FROM_* anywhere else.
        unsafe {
            env::set_var("SMTP_HOST", "127.0.0.1");
            env::set_var("SMTP_PORT", addr.port().to_string());
            env::set_var("SMTP_USER", "user");
            env::set_var("SMTP_PASS", "secret");
            env::set_var("FROM_EMAIL", "boot-probe@example.com");
            env::set_var("FROM_NAME", "Boot Probe");
            env::set_var("REPLY_TO_EMAIL", "replies@example.com");
        }

        let err = tokio::time::timeout(Duration::from_secs(10), LettreSMTPService::from_env())
            .await
            .expect("boot must not hang on a stalled relay")
            .err()
            .expect("a stalled relay must fail the boot check");
        assert!(
            err.to_string().contains("did not answer within 5s"),
            "the boot check must be bounded by the 5s timeout: {err}"
        );
    }

    /// A relay that accepts TCP and then stops answering must cost one bounded probe:
    /// lettre's only timeout is 60s per command, which would stall a sequential probe
    /// loop (and `/readyz`'s view of the other dependencies) for minutes.
    #[cfg(feature = "health")]
    #[tokio::test]
    async fn health_probe_is_bounded_when_relay_stalls() {
        let addr = scyph_test_support::spawn_hung_server().await;

        let service = LettreSMTPService {
            transport: AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous("127.0.0.1")
                .port(addr.port())
                .build(),
            from: "health-probe@example.com".to_string(),
            reply_to: None,
        };
        let registry = HealthRegistry::new();

        tokio::time::timeout(Duration::from_secs(10), service.check_health(&registry))
            .await
            .expect("a stalled relay must cost one bounded probe, not hang the loop");
        let snap = registry.snapshot().await.get("smtp_email").unwrap().clone();
        assert!(matches!(snap.status, Status::Sick));
        assert!(
            snap.details
                .as_deref()
                .unwrap_or_default()
                .contains("timed out after 5s"),
            "the probe must be bounded by the 5s timeout, not by another error: {:?}",
            snap.details
        );
    }

    fn test_service() -> LettreSMTPService {
        LettreSMTPService {
            transport: AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous("127.0.0.1").build(),
            from: "sender@example.com".to_string(),
            reply_to: None,
        }
    }

    fn message_with_attachments(
        attachments: Vec<crate::EmailAttachment>,
        text: Option<&str>,
    ) -> EmailMessage {
        EmailMessage {
            to: vec!["client@example.com".into()],
            subject: "Your appointment".into(),
            html: "<p>Hello</p>".into(),
            text: text.map(str::to_string),
            attachments,
        }
    }

    fn message_with(
        attachment: Option<crate::EmailAttachment>,
        text: Option<&str>,
    ) -> EmailMessage {
        message_with_attachments(attachment.into_iter().collect(), text)
    }

    fn built_message(msg: &EmailMessage) -> String {
        let service = test_service();
        let from = service.from.parse().unwrap();
        let to = "client@example.com".parse().unwrap();
        String::from_utf8_lossy(&service.build_message(&from, to, msg).unwrap().formatted())
            .into_owned()
    }

    fn build_message_error(msg: &EmailMessage) -> NotifyError {
        let service = test_service();
        let from = service.from.parse().unwrap();
        let to = "client@example.com".parse().unwrap();
        service
            .build_message(&from, to, msg)
            .expect_err("message must be rejected")
    }

    fn calendar_attachment() -> crate::EmailAttachment {
        crate::EmailAttachment {
            filename: "appointment.ics".into(),
            content_type: "text/calendar; charset=utf-8".into(),
            data: b"BEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n".to_vec(),
        }
    }

    fn binary_attachment() -> crate::EmailAttachment {
        crate::EmailAttachment {
            filename: "scan.bin".into(),
            content_type: "application/octet-stream".into(),
            data: vec![0x00, 0x80, 0xFF],
        }
    }

    /// Attachments must produce exactly one mixed container, with the body as a
    /// plain HTML part or as a nested alternative — never a mixed-inside-mixed.
    #[tokio::test]
    async fn attachments_wrap_the_body_in_one_multipart_mixed() {
        let html_only = built_message(&message_with(Some(calendar_attachment()), None));
        assert_eq!(
            html_only.matches("Content-Type: multipart/mixed").count(),
            1,
            "{html_only}"
        );
        assert!(
            html_only.contains("Content-Type: text/html; charset=utf-8"),
            "{html_only}"
        );
        assert!(
            html_only.contains("Content-Disposition: attachment; filename=\"appointment.ics\""),
            "{html_only}"
        );
        assert!(html_only.contains("BEGIN:VCALENDAR"), "{html_only}");

        let with_plaintext =
            built_message(&message_with(Some(calendar_attachment()), Some("Hello")));
        assert_eq!(
            with_plaintext
                .matches("Content-Type: multipart/mixed")
                .count(),
            1,
            "{with_plaintext}"
        );
        assert_eq!(
            with_plaintext
                .matches("Content-Type: multipart/alternative")
                .count(),
            1,
            "{with_plaintext}"
        );
    }

    #[tokio::test]
    async fn bodies_without_attachments_keep_the_existing_layout() {
        let alternative = built_message(&message_with(None, Some("Hello")));
        assert_eq!(
            alternative
                .matches("Content-Type: multipart/alternative")
                .count(),
            1,
            "{alternative}"
        );
        assert_eq!(
            alternative.matches("Content-Type: multipart/mixed").count(),
            0,
            "{alternative}"
        );
        assert!(
            alternative.contains("Content-Type: text/plain; charset=utf-8"),
            "{alternative}"
        );
        assert!(
            alternative.contains("Content-Type: text/html; charset=utf-8"),
            "{alternative}"
        );

        let html_only = built_message(&message_with(None, None));
        assert_eq!(
            html_only
                .matches("Content-Type: multipart/alternative")
                .count(),
            0,
            "{html_only}"
        );
        assert_eq!(
            html_only.matches("Content-Type: multipart/mixed").count(),
            0,
            "{html_only}"
        );
        assert!(
            html_only.contains("Content-Type: text/html; charset=utf-8"),
            "{html_only}"
        );
    }

    #[tokio::test]
    async fn binary_attachments_are_base64_encoded() {
        let raw = built_message(&message_with(Some(binary_attachment()), None));
        assert!(raw.contains("Content-Transfer-Encoding: base64"), "{raw}");
        // base64 of [0x00, 0x80, 0xFF]
        assert!(raw.contains("AID/"), "{raw}");
    }

    #[tokio::test]
    async fn oversized_attachments_are_rejected() {
        let oversized = crate::EmailAttachment {
            data: vec![0; MAX_ATTACHMENT_BYTES + 1],
            ..binary_attachment()
        };
        let err = build_message_error(&message_with(Some(oversized), None));
        assert!(matches!(err, NotifyError::Internal(_)), "{err}");
        assert!(err.to_string().contains("over the"), "{err}");
    }

    #[tokio::test]
    async fn too_many_attachments_are_rejected() {
        let attachments = (0..=MAX_ATTACHMENT_COUNT)
            .map(|_| binary_attachment())
            .collect();
        let err = build_message_error(&message_with_attachments(attachments, None));
        assert!(matches!(err, NotifyError::Internal(_)), "{err}");
        assert!(err.to_string().contains("attachment limit"), "{err}");
    }

    #[tokio::test]
    async fn attachments_over_the_total_limit_are_rejected() {
        let half = MAX_ATTACHMENT_BYTES / 2 + 1;
        let attachments = vec![
            crate::EmailAttachment {
                data: vec![0; half],
                ..binary_attachment()
            },
            crate::EmailAttachment {
                data: vec![0; half],
                ..binary_attachment()
            },
        ];
        let err = build_message_error(&message_with_attachments(attachments, None));
        assert!(matches!(err, NotifyError::Internal(_)), "{err}");
        assert!(err.to_string().contains("total"), "{err}");
    }

    #[tokio::test]
    async fn invalid_attachment_mime_type_is_rejected_before_sending() {
        let mut attachment = calendar_attachment();
        attachment.content_type = "not a mime type".into();
        let err = build_message_error(&message_with(Some(attachment), None));
        assert!(matches!(err, NotifyError::Internal(_)), "{err}");
        assert!(
            err.to_string().contains("Invalid attachment MIME type"),
            "{err}"
        );
    }
}
