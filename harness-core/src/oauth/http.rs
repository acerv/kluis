// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Andrea Cervesato <andrea.cervesato@linux.dev>

//! HTTP transport for the `oauth2` crate, built on `reqwest`.

use std::future::Future;
use std::pin::Pin;

use oauth2::http::header::{HeaderValue, CONTENT_TYPE};
use oauth2::http::StatusCode;
use oauth2::url::form_urlencoded;
use oauth2::{AsyncHttpClient, HttpClientError, HttpRequest, HttpResponse};
use serde_json::{Map, Value};

use super::dpop::DpopKey;

/// Error returned by [`HttpClient`].
pub type HttpError = HttpClientError<reqwest::Error>;

/// How token requests encode their parameters.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum BodyFormat {
    /// `application/x-www-form-urlencoded`, as RFC 6749 requires.
    #[default]
    Form,
    /// A JSON object of strings, for servers that only accept JSON.
    Json,
}

/// `oauth2` HTTP client that never follows redirects.
#[derive(Debug)]
pub struct HttpClient {
    client: reqwest::Client,
    body: BodyFormat,
    dpop: Option<DpopKey>,
}

impl HttpClient {
    pub fn new(body: BodyFormat) -> Result<Self, HttpError> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(Box::new)?;
        Ok(Self {
            client,
            body,
            dpop: None,
        })
    }

    /// Prove with every request that it comes from the holder of `key`.
    pub fn with_dpop(mut self, key: DpopKey) -> Self {
        self.dpop = Some(key);
        self
    }

    /// The key requests were proven with.
    pub(crate) fn into_dpop(self) -> Option<DpopKey> {
        self.dpop
    }

    /// The underlying `reqwest` client.
    pub fn reqwest(&self) -> &reqwest::Client {
        &self.client
    }

    /// Re-encode a form `request` body according to [`Self::body`].
    fn encode(&self, mut request: HttpRequest) -> Result<HttpRequest, HttpError> {
        if self.body == BodyFormat::Form || request.body().is_empty() {
            return Ok(request);
        }
        let fields: Map<String, Value> = form_urlencoded::parse(request.body())
            .map(|(k, v)| (k.into_owned(), Value::String(v.into_owned())))
            .collect();
        *request.body_mut() =
            serde_json::to_vec(&fields).map_err(|e| HttpError::Other(e.to_string()))?;
        request
            .headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        Ok(request)
    }
}

impl HttpClient {
    /// Send `request`, proving it with the DPoP key, if any, for the
    /// authorization `code` it exchanges and the `nonce` the server wants.
    async fn send(
        &self,
        mut request: HttpRequest,
        code: Option<&str>,
        nonce: Option<&str>,
    ) -> Result<HttpResponse, HttpError> {
        if let Some(key) = &self.dpop {
            // The address without its query, as RFC 9449 asks.
            let uri = request.uri();
            let url = format!(
                "{}://{}{}",
                uri.scheme_str().unwrap_or_default(),
                uri.authority().map(|a| a.as_str()).unwrap_or_default(),
                uri.path()
            );
            let proof = key
                .proof(request.method().as_str(), &url, code, nonce)
                .and_then(|proof| Ok(HeaderValue::from_str(&proof)?))
                .map_err(|e| HttpError::Other(e.to_string()))?;
            request.headers_mut().insert("dpop", proof);
        }
        let request = request.try_into().map_err(Box::new)?;
        let response = self.client.execute(request).await.map_err(Box::new)?;
        let mut builder = oauth2::http::Response::builder()
            .status(response.status())
            .version(response.version());
        for (name, value) in response.headers() {
            builder = builder.header(name, value);
        }
        let body = response.bytes().await.map_err(Box::new)?;
        Ok(builder.body(body.to_vec())?)
    }
}

/// The nonce a server refusing a DPoP proof wants in the next one.
fn wanted_nonce(response: &HttpResponse) -> Option<&str> {
    let refused = response.status() == StatusCode::BAD_REQUEST
        && serde_json::from_slice::<Value>(response.body())
            .is_ok_and(|body| body["error"] == "use_dpop_nonce");
    refused
        .then(|| response.headers().get("dpop-nonce")?.to_str().ok())
        .flatten()
}

impl<'c> AsyncHttpClient<'c> for HttpClient {
    type Error = HttpError;
    type Future = Pin<Box<dyn Future<Output = Result<HttpResponse, HttpError>> + Send + Sync + 'c>>;

    fn call(&'c self, request: HttpRequest) -> Self::Future {
        Box::pin(async move {
            if self.dpop.is_none() {
                return self.send(self.encode(request)?, None, None).await;
            }
            let code = form_urlencoded::parse(request.body())
                .find(|(name, _)| name == "code")
                .map(|(_, code)| code.into_owned());
            let request = self.encode(request)?;
            let response = self.send(request.clone(), code.as_deref(), None).await?;
            match wanted_nonce(&response) {
                Some(nonce) => self.send(request, code.as_deref(), Some(nonce)).await,
                None => Ok(response),
            }
        })
    }
}
