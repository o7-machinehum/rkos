use crate::config::EmailSettings;
use anyhow::{Context, Result, bail, ensure};
use serde_json::json;
use std::{env, time::Duration};

#[derive(Clone, Copy)]
pub enum Purpose {
    Verify,
    Reset,
}

impl Purpose {
    pub fn name(self) -> &'static str {
        match self {
            Self::Verify => "verify-email",
            Self::Reset => "reset-password",
        }
    }

    pub fn lifetime(self) -> i64 {
        match self {
            Self::Verify => 60 * 60,
            Self::Reset => 30 * 60,
        }
    }
}

pub struct EmailLink {
    pub address: String,
    pub token: String,
    pub digest: String,
    pub purpose: Purpose,
}

pub struct Mailer {
    client: reqwest::Client,
    settings: EmailSettings,
    key: String,
    origin: String,
}

impl Mailer {
    pub fn new(settings: EmailSettings, origin: String) -> Result<Self> {
        let key = env::var("RESEND_API_KEY").context("Set RESEND_API_KEY for email delivery.")?;
        ensure!(!key.trim().is_empty(), "RESEND_API_KEY is empty.");
        ensure!(
            [
                &settings.from,
                &settings.verification_template,
                &settings.reset_template
            ]
            .into_iter()
            .all(|field| !field.trim().is_empty()),
            "Set email.from, email.verification_template and email.reset_template."
        );
        Ok(Self {
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(5))
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            settings,
            key,
            origin,
        })
    }

    pub async fn send(&self, link: EmailLink) -> Result<()> {
        let kind = link.purpose.name();
        let template = match link.purpose {
            Purpose::Verify => &self.settings.verification_template,
            Purpose::Reset => &self.settings.reset_template,
        };
        let data = json!({
            "from": self.settings.from,
            "to": [link.address],
            "template": {
                "id": template,
                "variables": { "LINK": format!("{}/#{}={}", self.origin, kind, link.token) },
            }
        });
        for attempt in 0..3 {
            let result = self
                .client
                .post("https://api.resend.com/emails")
                .bearer_auth(&self.key)
                .header("Idempotency-Key", format!("{kind}/{}", link.digest))
                .json(&data)
                .send()
                .await;
            let delay = Duration::from_millis(250 << attempt);
            let retry_after = match result {
                Ok(reply) if reply.status().is_success() => return Ok(()),
                Ok(reply) if reply.status().is_server_error() || reply.status().as_u16() == 429 => {
                    reply
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.parse::<u64>().ok())
                        .map(Duration::from_secs)
                }
                Ok(reply) => bail!("Resend rejected the send with status {}.", reply.status()),
                Err(_) => None,
            };
            if attempt == 2 || retry_after.is_some_and(|wait| wait > Duration::from_secs(5)) {
                break;
            }
            tokio::time::sleep(retry_after.unwrap_or(delay)).await;
        }
        bail!("Resend did not accept the email after retrying.")
    }
}
