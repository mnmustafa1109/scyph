use scyph_notify::{NoPushService, PushService, PushTemplate};
use std::sync::Arc;

struct TestPush {
    token: String,
    title: String,
    body: String,
}

impl PushTemplate for TestPush {
    fn token(&self) -> String {
        self.token.clone()
    }
    fn title(&self) -> String {
        self.title.clone()
    }
    fn body(&self) -> String {
        self.body.clone()
    }
}

#[tokio::test]
async fn test_push_template_send() {
    let push_service = Arc::new(NoPushService);
    let template = TestPush {
        token: "fcm_token_123".into(),
        title: "Hello".into(),
        body: "World".into(),
    };

    let res = push_service.send_template(&template).await;
    assert!(res.is_ok());
}

#[cfg(all(feature = "email", feature = "fcm"))]
mod composite_tests {
    use super::*;
    use scyph_notify::{
        CompositeNotification, EmailTemplate, NoEmailService, NotificationBroadcaster,
        TemplateEngine,
    };

    struct TestEmail {
        to: String,
        subject: String,
    }

    impl EmailTemplate for TestEmail {
        fn to(&self) -> Vec<String> {
            vec![self.to.clone()]
        }
        fn subject(&self) -> String {
            self.subject.clone()
        }
        fn template_name(&self) -> &str {
            "test.html"
        }
        fn context(&self) -> serde_json::Value {
            serde_json::json!({})
        }
    }

    struct TestEvent {
        token: String,
        email: String,
    }

    impl CompositeNotification for TestEvent {
        type Email = TestEmail;
        type Push = TestPush;

        fn email(&self) -> Option<Self::Email> {
            Some(TestEmail {
                to: self.email.clone(),
                subject: "Test Subject".into(),
            })
        }

        fn push(&self) -> Option<Self::Push> {
            Some(TestPush {
                token: self.token.clone(),
                title: "Test Title".into(),
                body: "Test Body".into(),
            })
        }
    }

    #[tokio::test]
    async fn test_broadcaster() {
        let email_service = Arc::new(NoEmailService);
        let push_service = Arc::new(NoPushService);

        let temp_dir = std::env::temp_dir().join("scyph_notify_test");
        let _ = std::fs::create_dir_all(&temp_dir);
        let test_file = temp_dir.join("test.html");
        let _ = std::fs::write(&test_file, "<h1>Hello</h1>");

        let glob = format!("{}/*.html", temp_dir.display());
        let engine = Arc::new(TemplateEngine::from_glob(&glob).unwrap());

        let broadcaster = Arc::new(NotificationBroadcaster::new(
            email_service,
            push_service,
            engine,
        ));

        let event = TestEvent {
            token: "token123".into(),
            email: "user@example.com".into(),
        };

        let res = broadcaster.broadcast(&event).await;
        assert!(res.is_ok());

        broadcaster.broadcast_background(event);

        let _ = std::fs::remove_file(test_file);
    }
}

#[cfg(feature = "email")]
mod template_tests {
    use scyph_notify::TemplateEngine;

    /// A glob that matches nothing (missing `templates/` directory, wrong working
    /// directory) must fail at construction instead of booting an engine whose every
    /// render fails later, at request time.
    #[test]
    fn from_glob_rejects_a_glob_that_matches_nothing() {
        let err = TemplateEngine::from_glob("/nonexistent-scyph-templates/**/*.html")
            .err()
            .expect("an empty glob must not produce an engine");
        assert!(err.to_string().contains("matched no templates"), "{err}");
    }
}

#[cfg(feature = "email")]
mod attachment_tests {
    use scyph_notify::{EmailAttachment, EmailTemplate, TemplateEngine};

    struct InviteEmail {
        to: String,
        ics: String,
    }

    impl EmailTemplate for InviteEmail {
        fn to(&self) -> Vec<String> {
            vec![self.to.clone()]
        }

        fn subject(&self) -> String {
            "Your appointment".into()
        }

        fn template_name(&self) -> &str {
            "invite.html"
        }

        fn context(&self) -> serde_json::Value {
            serde_json::json!({ "when": "02 Dec 2026, 10:00" })
        }

        fn attachments(&self) -> Vec<EmailAttachment> {
            vec![EmailAttachment {
                filename: "appointment.ics".into(),
                content_type: "text/calendar; charset=utf-8".into(),
                data: self.ics.clone().into_bytes(),
            }]
        }
    }

    #[test]
    fn rendered_email_carries_template_attachments() {
        let dir = std::env::temp_dir().join("scyph_notify_attachment_test");
        let _ = std::fs::create_dir_all(&dir);
        std::fs::write(dir.join("invite.html"), "<p>{{ when }}</p>").unwrap();
        std::fs::write(dir.join("invite.txt"), "{{ when }}").unwrap();
        let engine = TemplateEngine::from_dir(dir.to_str().unwrap()).unwrap();

        let message = engine
            .render_email(&InviteEmail {
                to: "client@example.com".into(),
                ics: "BEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n".into(),
            })
            .expect("email renders");
        assert!(message.html.contains("02 Dec 2026"));
        assert_eq!(message.attachments.len(), 1);
        assert_eq!(message.attachments[0].filename, "appointment.ics");
        assert_eq!(
            message.attachments[0].content_type,
            "text/calendar; charset=utf-8"
        );
        assert!(String::from_utf8_lossy(&message.attachments[0].data).contains("BEGIN:VCALENDAR"));

        let _ = std::fs::remove_file(dir.join("invite.html"));
        let _ = std::fs::remove_file(dir.join("invite.txt"));
    }
}
