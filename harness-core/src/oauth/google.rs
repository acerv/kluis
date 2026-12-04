// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Andrea Cervesato <andrea.cervesato@linux.dev>

//! Google AI plan login.
//!
//! Google lets an application use the plan of its users only through an
//! OAuth client it approved for that application. There is none here: the
//! user brings one.

use genai::resolver::AuthData;
use genai::Headers;

use super::flow::{Flow, FlowConfig, Token};
use super::http::BodyFormat;
use super::store::OAuthFile;
use super::{OAuthProvider, Provider, Tokens};
use crate::Error;

const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
/// What the approved clients ask for; requests only need the last one.
const SCOPES: &[&str] = &[
    "openid",
    "email",
    "profile",
    "https://www.googleapis.com/auth/generative-language.peruserquota",
];
const CALLBACK_PATH: &str = "/oauth2callback";
const API_URL: &str = "https://generativelanguage.googleapis.com/v1beta/";
/// The Interactions API method drawing on the plan of the user.
const INTERACTIONS: &str = "interactions:createPerUserQuota";

/// Google login settings.
#[derive(Debug, Clone, Default)]
pub struct Google {
    /// `None` without an OAuth client to log in with.
    flow: Option<FlowConfig>,
    models: Vec<String>,
}

impl Google {
    /// Google login through the OAuth client `client_id`, a desktop one.
    pub fn new(client_id: String, client_secret: Option<String>) -> Self {
        Self::with_flow(FlowConfig {
            client_id,
            client_secret,
            token_url: TOKEN_URL.into(),
            scopes: SCOPES.iter().map(|&s| s.into()).collect(),
            auth_params: Vec::new(),
            verifier_as_state: false,
            body: BodyFormat::Form,
            dpop: true,
            // Desktop clients may come back to any local port.
            flow: Flow::Callback {
                auth_url: AUTH_URL.into(),
                port: 0,
                path: CALLBACK_PATH.into(),
            },
        })
    }

    /// Google login through custom `flow` settings.
    pub fn with_flow(flow: FlowConfig) -> Self {
        Self {
            flow: Some(flow),
            models: Vec::new(),
        }
    }

    /// Offer `models`: Google does not list the ones of a plan.
    pub fn with_models(mut self, models: Vec<String>) -> Self {
        self.models = models;
        self
    }
}

impl Provider for Google {
    type Credentials = Tokens;

    const ID: OAuthProvider = OAuthProvider::Google;

    fn flow(&self) -> Result<&FlowConfig, Error> {
        self.flow.as_ref().ok_or_else(|| {
            "google login needs an OAuth client: set `client_id` under [google] in auth.toml".into()
        })
    }

    fn slot<'a>(&self, file: &'a mut OAuthFile) -> &'a mut Option<Tokens> {
        &mut file.google
    }

    async fn login(&self, token: &Token) -> Result<Tokens, Error> {
        Ok(Tokens::from_token(token, None))
    }

    fn expires_soon(&self, creds: &Tokens) -> bool {
        creds.expires_soon()
    }

    fn expired(&self, creds: &Tokens) -> bool {
        creds.expired()
    }

    async fn refresh(&self, creds: &Tokens) -> Result<Tokens, Error> {
        creds.refresh(Self::ID, self.flow()?).await
    }

    fn access_token<'a>(&self, creds: &'a Tokens) -> &'a str {
        &creds.access_token
    }

    fn auth(&self, creds: &Tokens, endpoint: Option<&str>) -> AuthData {
        AuthData::RequestOverride {
            url: format!("{}{INTERACTIONS}", endpoint.unwrap_or(API_URL)),
            headers: Headers::from([("authorization", format!("Bearer {}", creds.access_token))]),
        }
    }

    async fn models(&self, _: &Tokens, _: Option<&str>) -> Result<Vec<String>, Error> {
        Ok(self.models.clone())
    }
}
