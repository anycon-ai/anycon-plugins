//! 官方插件的连接范围、入站事件和出站操作。

mod feishu;
mod github;
mod gitlab;
mod telegram;
#[cfg(test)]
mod tests;

pub use gitlab::PollFailed;
pub use telegram::{configure_webhook as configure_telegram_webhook, TelegramSetupError};

use anycon_protocol::integration::{
    IntegrationCapability as Capability, IntegrationEvent, IntegrationEventKind as Kind, IntegrationFields,
    IntegrationPluginOpen, IntegrationPluginPoll, IntegrationPluginPollResult, IntegrationPluginSend,
    IntegrationPluginSendResult as Outcome, IntegrationWebhookRequest, IntegrationWebhookResult,
};
use anycon_webhook_verify::{secret, verify, Verified, BODY_LIMIT};
use base64::{engine::general_purpose::STANDARD, Engine};
use http::{HeaderMap, HeaderName, HeaderValue};
use serde_json::Value;

use crate::api::Api;

#[derive(Clone, Copy)]
pub enum Platform {
    GitHub,
    GitLab,
    FeishuCustom,
    FeishuApp,
    Telegram,
}

impl Platform {
    pub fn parse(id: &str) -> Option<Self> {
        match id {
            "github" => Some(Self::GitHub),
            "gitlab" => Some(Self::GitLab),
            "feishu-custom" => Some(Self::FeishuCustom),
            "feishu-app" => Some(Self::FeishuApp),
            "telegram" => Some(Self::Telegram),
            _ => None,
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::GitHub => "github",
            Self::GitLab => "gitlab",
            Self::FeishuCustom => "feishu-custom",
            Self::FeishuApp => "feishu-app",
            Self::Telegram => "telegram",
        }
    }

    pub fn manifest(self) -> &'static str {
        match self {
            Self::GitHub => include_str!("../manifests/github.toml"),
            Self::GitLab => include_str!("../manifests/gitlab.toml"),
            Self::FeishuCustom => include_str!("../manifests/feishu-custom.toml"),
            Self::FeishuApp => include_str!("../manifests/feishu-app.toml"),
            Self::Telegram => include_str!("../manifests/telegram.toml"),
        }
    }
}

pub struct Connection {
    platform: Platform,
    data: IntegrationPluginOpen,
    api: Api,
    gitlab: gitlab::State,
}

/// 错误文本在协议上保持固定，不拼接设置、请求或平台响应。
#[derive(Debug, thiserror::Error)]
#[error("invalid platform connection settings")]
pub struct InvalidConnection;

impl Connection {
    pub fn open(platform: Platform, data: IntegrationPluginOpen) -> Result<(Self, String), InvalidConnection> {
        let supported = match platform {
            Platform::GitHub => &[Capability::ReceiveHttp, Capability::ReplyText][..],
            Platform::GitLab => &[Capability::ReceivePoll, Capability::ReplyText],
            Platform::FeishuCustom => &[Capability::SendText],
            Platform::FeishuApp | Platform::Telegram => {
                &[Capability::ReceiveHttp, Capability::SendText, Capability::ReplyText]
            }
        };
        if data.capabilities.is_empty() || data.capabilities.iter().any(|c| !supported.contains(c)) {
            return Err(InvalidConnection);
        }
        let connection = Self { platform, data, api: Api::new(), gitlab: gitlab::State::default() };
        let account = match platform {
            Platform::GitHub => github::account(&connection),
            Platform::GitLab => gitlab::account(&connection),
            Platform::FeishuCustom => feishu::custom_account(&connection),
            Platform::FeishuApp => feishu::app_account(&connection),
            Platform::Telegram => telegram::account(&connection),
        }
        .ok_or(InvalidConnection)?;
        Ok((connection, account))
    }

    pub fn webhook(&self, request: IntegrationWebhookRequest) -> IntegrationWebhookResult {
        if !self.allows(Capability::ReceiveHttp) || request.body_base64.len() > BODY_LIMIT.div_ceil(3) * 4 {
            return IntegrationWebhookResult::Reject;
        }
        let Ok(body) = STANDARD.decode(request.body_base64) else {
            return IntegrationWebhookResult::Reject;
        };
        let mut headers = HeaderMap::new();
        for (key, value) in request.headers {
            let (Ok(key), Ok(value)) = (HeaderName::try_from(key), HeaderValue::try_from(value)) else {
                return IntegrationWebhookResult::Reject;
            };
            headers.append(key, value);
        }
        match verify(self.platform.id(), &self.data.secrets, &headers, &body, request.received_at_ms) {
            Ok(Verified::Event(payload)) => {
                let event = match self.platform {
                    Platform::GitHub => github::event(self, &headers, &payload),
                    Platform::FeishuApp => feishu::event(self, &payload),
                    Platform::Telegram => telegram::event(self, &payload),
                    Platform::GitLab | Platform::FeishuCustom => None,
                };
                match event {
                    Some(event) => IntegrationWebhookResult::Events { events: vec![event] },
                    None => IntegrationWebhookResult::Ignore,
                }
            }
            Ok(Verified::Challenge(challenge)) => IntegrationWebhookResult::Challenge { challenge },
            Ok(Verified::Ignore) => IntegrationWebhookResult::Ignore,
            Err(_) => IntegrationWebhookResult::Reject,
        }
    }

    pub async fn send(&self, request: IntegrationPluginSend) -> Outcome {
        let allowed = match (&request.target, &request.reply_ref) {
            (Some(_), None) => self.allows(Capability::SendText),
            (None, Some(_)) => self.allows(Capability::ReplyText),
            _ => false,
        };
        if !allowed {
            return Outcome::Failed;
        }
        if request.text.trim().is_empty() || request.text.len() > 16 * 1024 {
            return Outcome::Failed;
        }
        let result = match self.platform {
            Platform::GitHub => github::reply(self, request).await,
            Platform::GitLab => gitlab::reply(self, request).await,
            Platform::FeishuCustom => feishu::send_custom(self, request).await,
            Platform::FeishuApp => feishu::send_app(self, request).await,
            Platform::Telegram => telegram::send(self, request).await,
        };
        result.unwrap_or_else(|error| error)
    }

    /// 这个连接是否由节点轮询收件。
    pub fn polls(&self) -> bool {
        self.allows(Capability::ReceivePoll)
    }

    pub async fn poll(&mut self, request: IntegrationPluginPoll) -> Result<IntegrationPluginPollResult, PollFailed> {
        let source = gitlab::Source::new(self).filter(|_| self.polls()).ok_or(PollFailed)?;
        self.gitlab.poll(&self.api, &source, request.cursor).await
    }

    fn allows(&self, capability: Capability) -> bool {
        self.data.capabilities.contains(&capability)
    }

    fn config(&self, key: &str) -> Option<&str> {
        self.data.config.get(key).map(String::as_str).filter(|v| !v.is_empty())
    }

    fn secret(&self, key: &str) -> Option<&str> {
        secret(&self.data.secrets, key).ok()
    }

    fn sender_allowed(&self, sender: &str) -> bool {
        self.config("allowed_senders").is_some_and(|ids| ids.split(',').any(|id| id.trim() == sender))
    }

    fn command(&self) -> Option<&str> {
        self.command_or("todo")
    }

    fn command_or<'a>(&'a self, default: &'a str) -> Option<&'a str> {
        let command = self.config("command").unwrap_or(default);
        (command.len() <= 32 && command.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')).then_some(command)
    }
}

fn token(text: &str, limit: usize) -> bool {
    !text.is_empty() && text.len() <= limit && text.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}

fn positive_id(value: &Value) -> Option<String> {
    value.as_u64().filter(|id| *id != 0).map(|id| id.to_string())
}

fn positive_number(value: &str) -> Option<u64> {
    value.parse::<u64>().ok().filter(|id| *id > 0 && id.to_string() == value)
}

fn valid_id(value: &Value, prefix: &str) -> Option<String> {
    value.as_str().filter(|s| s.starts_with(prefix) && token(s, 128)).map(str::to_owned)
}

fn command_text<'a>(input: &'a str, expected: &str) -> Option<&'a str> {
    let input = input.trim_start();
    let (command, text) = input.split_once(char::is_whitespace)?;
    let text = text.trim();
    (command == expected && !text.is_empty() && text.len() <= 8192 && !text.contains('\0')).then_some(text)
}

fn signal(id: String, name: &str, business_key: String, fields: IntegrationFields) -> IntegrationEvent {
    IntegrationEvent {
        id,
        name: name.into(),
        kind: Kind::Signal,
        occurred_at_ms: None,
        fields,
        business_key: Some(business_key),
        sender: None,
        text: None,
        reply_ref: None,
    }
}

fn message(
    id: String,
    name: &str,
    business_key: String,
    fields: IntegrationFields,
    sender: String,
    text: &str,
    reply_ref: Option<String>,
) -> IntegrationEvent {
    IntegrationEvent {
        id,
        name: name.into(),
        kind: Kind::Message,
        occurred_at_ms: None,
        fields,
        business_key: Some(business_key),
        sender: Some(sender),
        text: Some(text.to_owned()),
        reply_ref,
    }
}
