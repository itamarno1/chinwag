//! REST client with the headers the web client sends.

use crate::Error;
use crate::id::Id;
use crate::model::{Message, User};
use crate::props::ClientProperties;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::{Method, StatusCode};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::sync::{Arc, RwLock};
use std::time::Duration;

pub const API_BASE: &str = "https://discord.com/api/v9";
const MAX_RETRIES: u32 = 3;

#[derive(Clone)]
pub struct Http {
    inner: Arc<Inner>,
}

struct Inner {
    client: reqwest::Client,
    token: RwLock<String>,
    props: Arc<ClientProperties>,
}

impl Http {
    pub fn new(token: String, props: Arc<ClientProperties>) -> Result<Self, Error> {
        crate::ensure_crypto_provider();
        let mut h = HeaderMap::new();
        let mut put = |k: &'static str, v: &str| {
            if let Ok(v) = HeaderValue::from_str(v) {
                h.insert(HeaderName::from_static(k), v);
            }
        };
        put("accept", "*/*");
        put("accept-language", &format!("{},en;q=0.9", props.locale));
        put("origin", "https://discord.com");
        put("referer", "https://discord.com/channels/@me");
        put("sec-ch-ua-mobile", "?0");
        put("sec-ch-ua-platform", "\"Linux\"");
        put("x-debug-options", "bugReporterEnabled");
        put("x-discord-locale", &props.locale);
        put("x-discord-timezone", &props.timezone);
        put("x-super-properties", &props.super_properties_header());

        let client = reqwest::Client::builder()
            .user_agent(&props.user_agent)
            .default_headers(h)
            .timeout(Duration::from_secs(30))
            .build()?;
        Ok(Self { inner: Arc::new(Inner { client, token: RwLock::new(token), props }) })
    }

    pub fn props(&self) -> &Arc<ClientProperties> {
        &self.inner.props
    }

    pub fn token(&self) -> String {
        self.inner.token.read().unwrap().clone()
    }

    pub fn set_token(&self, token: String) {
        *self.inner.token.write().unwrap() = token;
    }

    /// Sends a request, retrying on 429 using Discord's `retry_after`.
    async fn send(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<&Value>,
    ) -> Result<reqwest::Response, Error> {
        let url = format!("{API_BASE}{path}");
        let mut attempt = 0;
        loop {
            let mut req = self.inner.client.request(method.clone(), &url).header("authorization", self.token());
            if !query.is_empty() {
                req = req.query(query);
            }
            if let Some(b) = body {
                req = req.json(b);
            }
            let resp = req.send().await?;
            let status = resp.status();
            if status.is_success() {
                return Ok(resp);
            }
            if status == StatusCode::TOO_MANY_REQUESTS && attempt < MAX_RETRIES {
                attempt += 1;
                let v: Value = resp.json().await.unwrap_or_default();
                let secs = v["retry_after"].as_f64().unwrap_or(1.0).clamp(0.05, 60.0);
                tracing::warn!(path, secs, "rate limited, retrying");
                tokio::time::sleep(Duration::from_secs_f64(secs)).await;
                continue;
            }
            if status == StatusCode::UNAUTHORIZED {
                return Err(Error::Unauthorized);
            }
            let v: Value = resp.json().await.unwrap_or_default();
            if v.get("captcha_key").is_some() {
                return Err(Error::CaptchaRequired);
            }
            return Err(Error::Api {
                status: status.as_u16(),
                code: v["code"].as_u64(),
                message: v["message"].as_str().unwrap_or("unknown error").to_string(),
            });
        }
    }

    async fn json<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<&Value>,
    ) -> Result<T, Error> {
        let bytes = self.send(method, path, query, body).await?.bytes().await?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    async fn empty(&self, method: Method, path: &str, body: Option<&Value>) -> Result<(), Error> {
        self.send(method, path, &[], body).await.map(drop)
    }

    /// `GET /users/@me`, also used to validate a token.
    pub async fn current_user(&self) -> Result<User, Error> {
        self.json(Method::GET, "/users/@me", &[], None).await
    }

    /// Up to `limit` messages before `before` (or the newest), oldest first.
    pub async fn messages(&self, channel: Id, before: Option<Id>, limit: u8) -> Result<Vec<Message>, Error> {
        let mut q = vec![("limit", limit.to_string())];
        if let Some(b) = before {
            q.push(("before", b.to_string()));
        }
        let mut msgs: Vec<Message> = self.json(Method::GET, &format!("/channels/{channel}/messages"), &q, None).await?;
        msgs.reverse();
        Ok(msgs)
    }

    pub async fn send_message(
        &self,
        channel: Id,
        guild: Option<Id>,
        content: &str,
        nonce: &str,
        reply_to: Option<Id>,
    ) -> Result<Message, Error> {
        let mut body = json!({
            "mobile_network_type": "unknown",
            "content": content,
            "nonce": nonce,
            "tts": false,
            "flags": 0,
        });
        if let Some(mid) = reply_to {
            let mut r = json!({ "channel_id": channel, "message_id": mid });
            if let Some(g) = guild {
                r["guild_id"] = json!(g);
            }
            body["message_reference"] = r;
        }
        self.json(Method::POST, &format!("/channels/{channel}/messages"), &[], Some(&body)).await
    }

    pub async fn edit_message(&self, channel: Id, message: Id, content: &str) -> Result<Message, Error> {
        let body = json!({ "content": content });
        self.json(Method::PATCH, &format!("/channels/{channel}/messages/{message}"), &[], Some(&body)).await
    }

    pub async fn delete_message(&self, channel: Id, message: Id) -> Result<(), Error> {
        self.empty(Method::DELETE, &format!("/channels/{channel}/messages/{message}"), None).await
    }

    pub async fn typing(&self, channel: Id) -> Result<(), Error> {
        self.empty(Method::POST, &format!("/channels/{channel}/typing"), None).await
    }

    /// Exchanges a QR-login ticket for an encrypted token (unauthenticated).
    pub async fn remote_auth_login(&self, ticket: &str) -> Result<String, Error> {
        let body = json!({ "ticket": ticket });
        let v: Value = self.json(Method::POST, "/users/@me/remote-auth/login", &[], Some(&body)).await?;
        v["encrypted_token"].as_str().map(str::to_string).ok_or(Error::Api {
            status: 200,
            code: None,
            message: "no encrypted_token in the response".into(),
        })
    }

    /// Marks messages up to `message` as read. `flags`/`last_viewed` are only
    /// sent when they differ from the stored read state, like the official client.
    pub async fn ack(
        &self,
        channel: Id,
        message: Id,
        flags: Option<u64>,
        last_viewed: Option<u64>,
    ) -> Result<(), Error> {
        let mut body = json!({ "token": null });
        if let Some(f) = flags {
            body["flags"] = json!(f);
        }
        if let Some(lv) = last_viewed {
            body["last_viewed"] = json!(lv);
        }
        self.empty(Method::POST, &format!("/channels/{channel}/messages/{message}/ack"), Some(&body)).await
    }
}
