// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Andrea Cervesato <andrea.cervesato@linux.dev>

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use aws_lc_rs::digest::{digest, SHA256};
use aws_lc_rs::signature::{UnparsedPublicKey, ECDSA_P256_SHA256_FIXED};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use common::web::{Reply, WebServer};
use genai::adapter::AdapterKind;
use genai::resolver::AuthData;
use harness_core::oauth::anthropic::Anthropic;
use harness_core::oauth::dpop::DpopKey;
use harness_core::oauth::flow::{self, Flow, FlowConfig, Login};
use harness_core::oauth::google::Google;
use harness_core::oauth::http::{BodyFormat, HttpClient};
use harness_core::oauth::{OAuthProvider, OAuthStore};
use harness_core::{Agent, AuthConfig, CredentialSource, RetryPolicy};
use oauth2::http::{header::CONTENT_TYPE, Method, Request};
use oauth2::url::Url;
use oauth2::{AsyncHttpClient, TokenResponse};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

fn token_reply() -> (u16, Value) {
    (
        200,
        json!({
            "access_token": "at-1",
            "refresh_token": "rt-1",
            "token_type": "Bearer",
            "expires_in": 3600,
            "account": {"uuid": "ignored"}
        }),
    )
}

fn config(server: &WebServer, flow: Flow) -> FlowConfig {
    FlowConfig {
        client_id: "cid".into(),
        client_secret: None,
        token_url: server.url("/token"),
        scopes: vec!["a".into(), "b".into()],
        auth_params: vec![("code".into(), "true".into())],
        verifier_as_state: false,
        body: BodyFormat::Json,
        dpop: false,
        flow,
    }
}

fn query(url: &str, name: &str) -> Option<String> {
    Url::parse(url)
        .unwrap()
        .query_pairs()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.into_owned())
}

/// Send a GET for `target` to the local callback server and return the reply.
async fn browse(port: u16, target: &str) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let req = format!("GET {target} HTTP/1.1\r\nhost: localhost\r\n\r\n");
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut resp = String::new();
    stream.read_to_string(&mut resp).await.unwrap();
    resp
}

fn form_request(url: &str) -> Request<Vec<u8>> {
    Request::builder()
        .method(Method::POST)
        .uri(url)
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(b"grant_type=refresh_token&scope=a+b&x=%26".to_vec())
        .unwrap()
}

#[tokio::test]
async fn http_form_body_is_sent_unchanged() {
    let server = WebServer::start(vec![(200, json!({"ok": true}))]).await;
    let http = HttpClient::new(BodyFormat::Form).unwrap();
    let resp = http
        .call(form_request(&server.url("/token")))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.body(), br#"{"ok":true}"#);

    let req = &server.requests()[0];
    assert_eq!(req.method, "POST");
    assert_eq!(req.path, "/token");
    assert_eq!(
        req.header("content-type"),
        Some("application/x-www-form-urlencoded")
    );
    assert_eq!(req.body, "grant_type=refresh_token&scope=a+b&x=%26");
}

#[tokio::test]
async fn paste_login_builds_pkce_url_and_exchanges_code() {
    let server = WebServer::start(vec![token_reply()]).await;
    let flow = Flow::Paste {
        auth_url: "https://auth.example/authorize".into(),
        redirect_uri: "https://auth.example/callback".into(),
    };
    let Login::Paste(login) = flow::start(&config(&server, flow)).await.unwrap() else {
        panic!("expected a paste login");
    };
    let url = login.url().to_owned();
    assert!(url.starts_with("https://auth.example/authorize?"), "{url}");
    assert_eq!(query(&url, "client_id").as_deref(), Some("cid"));
    assert_eq!(query(&url, "response_type").as_deref(), Some("code"));
    assert_eq!(query(&url, "scope").as_deref(), Some("a b"));
    assert_eq!(query(&url, "code").as_deref(), Some("true"));
    assert_eq!(
        query(&url, "code_challenge_method").as_deref(),
        Some("S256")
    );
    assert!(query(&url, "code_challenge").is_some());
    let state = query(&url, "state").unwrap();

    let token = login.finish(&format!(" the-code#{state}\n")).await.unwrap();
    assert_eq!(token.access_token().secret(), "at-1");
    assert_eq!(token.refresh_token().unwrap().secret(), "rt-1");

    let body = server.requests()[0].json();
    assert_eq!(body["grant_type"], "authorization_code");
    assert_eq!(body["code"], "the-code");
    assert_eq!(body["state"], state.as_str());
    assert_eq!(body["client_id"], "cid");
    assert_eq!(body["redirect_uri"], "https://auth.example/callback");
    assert!(body["code_verifier"].as_str().unwrap().len() >= 43);
}

#[tokio::test]
async fn paste_login_accepts_redirect_url_and_verifier_state() {
    let server = WebServer::start(vec![token_reply(), token_reply()]).await;
    let flow = Flow::Paste {
        auth_url: "https://auth.example/authorize".into(),
        redirect_uri: "https://auth.example/callback".into(),
    };
    let mut cfg = config(&server, flow);
    cfg.verifier_as_state = true;

    let Login::Paste(login) = flow::start(&cfg).await.unwrap() else {
        panic!("expected a paste login");
    };
    let state = query(login.url(), "state").unwrap();
    let input = format!("https://auth.example/callback?code=c-url&state={state}");
    login.finish(&input).await.unwrap();

    let Login::Paste(login) = flow::start(&cfg).await.unwrap() else {
        panic!("expected a paste login");
    };
    let state = query(login.url(), "state").unwrap();
    login
        .finish(&format!("code=c-query&state={state}"))
        .await
        .unwrap();

    let reqs = server.requests();
    let (first, second) = (reqs[0].json(), reqs[1].json());
    assert_eq!(first["code"], "c-url");
    assert_eq!(first["state"], first["code_verifier"]);
    assert_eq!(second["code"], "c-query");
    assert_eq!(second["state"], second["code_verifier"]);
}

#[tokio::test]
async fn paste_login_rejects_state_mismatch() {
    let server = WebServer::start(vec![token_reply()]).await;
    let flow = Flow::Paste {
        auth_url: "https://auth.example/authorize".into(),
        redirect_uri: "https://auth.example/callback".into(),
    };
    let Login::Paste(login) = flow::start(&config(&server, flow)).await.unwrap() else {
        panic!("expected a paste login");
    };
    let err = login.finish("code#forged").await.unwrap_err().to_string();
    assert!(err.contains("state mismatch"), "{err}");
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn callback_login_receives_browser_redirect() {
    let server = WebServer::start(vec![token_reply()]).await;
    let flow = Flow::Callback {
        auth_url: "https://auth.example/authorize".into(),
        port: 0,
        path: "/cb".into(),
    };
    let Login::Callback(login) = flow::start(&config(&server, flow)).await.unwrap() else {
        panic!("expected a callback login");
    };
    let port = login.port();
    let redirect = format!("http://127.0.0.1:{port}/cb");
    assert_eq!(query(login.url(), "redirect_uri"), Some(redirect.clone()));
    let state = query(login.url(), "state").unwrap();

    let browser = tokio::spawn(async move {
        let other = browse(port, "/favicon.ico").await;
        let done = browse(port, &format!("/cb?code=c-1&state={state}")).await;
        (other, done)
    });
    let token = login.finish().await.unwrap();
    assert_eq!(token.access_token().secret(), "at-1");

    let (other, done) = browser.await.unwrap();
    assert!(other.starts_with("HTTP/1.1 404"), "{other}");
    assert!(done.starts_with("HTTP/1.1 200"), "{done}");
    let body = server.requests()[0].json();
    assert_eq!(body["code"], "c-1");
    assert_eq!(body["redirect_uri"], redirect.as_str());
}

#[tokio::test]
async fn callback_login_reports_provider_error() {
    let server = WebServer::start(vec![]).await;
    let flow = Flow::Callback {
        auth_url: "https://auth.example/authorize".into(),
        port: 0,
        path: "/cb".into(),
    };
    let Login::Callback(login) = flow::start(&config(&server, flow)).await.unwrap() else {
        panic!("expected a callback login");
    };
    let port = login.port();
    let state = query(login.url(), "state").unwrap();
    let browser = tokio::spawn(async move {
        // Not from the provider, which knows the state: the login goes on.
        let stray = [
            browse(port, "/cb?error=stray").await,
            browse(port, "/cb?code=c-0&state=other").await,
            browse(port, "/cb").await,
        ];
        let denied = browse(port, &format!("/cb?error=access_denied&state={state}")).await;
        (stray, denied)
    });
    let err = login.finish().await.unwrap_err().to_string();
    assert!(err.contains("access_denied"), "{err}");
    let (stray, denied) = browser.await.unwrap();
    for reply in stray.iter().chain([&denied]) {
        assert!(reply.starts_with("HTTP/1.1 400"), "{reply}");
    }
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn device_login_polls_for_token() {
    let server = WebServer::start(vec![
        (
            200,
            json!({
                "device_code": "dc",
                "user_code": "ABCD-1234",
                "verification_uri": "https://auth.example/device",
                "expires_in": 900,
                "interval": 1
            }),
        ),
        token_reply(),
    ])
    .await;
    let flow = Flow::Device {
        device_url: server.url("/device"),
    };
    let mut cfg = config(&server, flow);
    cfg.body = BodyFormat::Form;
    let Login::Device(login) = flow::start(&cfg).await.unwrap() else {
        panic!("expected a device login");
    };
    assert_eq!(login.url(), "https://auth.example/device");
    assert_eq!(login.user_code(), "ABCD-1234");
    let token = login.finish().await.unwrap();
    assert_eq!(token.access_token().secret(), "at-1");

    let reqs = server.requests();
    assert_eq!(reqs[0].path, "/device");
    assert!(reqs[0].body.contains("scope=a+b"), "{}", reqs[0].body);
    assert_eq!(reqs[1].path, "/token");
    assert!(reqs[1].body.contains("device_code=dc"), "{}", reqs[1].body);
}

#[tokio::test]
async fn refresh_sends_refresh_token_and_reports_errors() {
    let server = WebServer::start(vec![
        token_reply(),
        (400, json!({"error": "invalid_grant"})),
    ])
    .await;
    let cfg = config(
        &server,
        Flow::Device {
            device_url: server.url("/device"),
        },
    );
    let token = flow::refresh(&cfg, "rt-0", None).await.unwrap();
    assert_eq!(token.access_token().secret(), "at-1");
    let body = server.requests()[0].json();
    assert_eq!(body["grant_type"], "refresh_token");
    assert_eq!(body["refresh_token"], "rt-0");

    let err = flow::refresh(&cfg, "rt-0", None)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("invalid_grant"), "{err}");
}

#[tokio::test]
async fn client_secret_is_sent_with_the_client_id() {
    let server = WebServer::start(vec![token_reply(), token_reply()]).await;
    let mut cfg = config(
        &server,
        Flow::Paste {
            auth_url: "https://auth.example/authorize".into(),
            redirect_uri: "https://auth.example/callback".into(),
        },
    );
    cfg.client_secret = Some("s3cret".into());
    assert!(!format!("{cfg:?}").contains("s3cret"));

    let Login::Paste(login) = flow::start(&cfg).await.unwrap() else {
        panic!("expected a paste login");
    };
    // Not in the page the user opens.
    assert!(!login.url().contains("s3cret"), "{}", login.url());
    login.finish("the-code").await.unwrap();
    flow::refresh(&cfg, "rt-0", None).await.unwrap();

    for req in server.requests() {
        assert_eq!(req.header("authorization"), None);
        let body = req.json();
        assert_eq!(body["client_id"], "cid");
        assert_eq!(body["client_secret"], "s3cret");
    }
}

/// The header and claims of the DPoP `proof` a request carries, once its
/// signature is found to be made with the key it names.
fn checked_proof(req: &common::web::Request) -> (Value, Value) {
    let proof = req.header("dpop").expect("a DPoP proof");
    let (signed, signature) = proof.rsplit_once('.').unwrap();
    let decode = |part: &str| URL_SAFE_NO_PAD.decode(part).unwrap();
    let json = |part: &str| serde_json::from_slice::<Value>(&decode(part)).unwrap();
    let (header, claims) = signed.split_once('.').unwrap();
    let (header, claims) = (json(header), json(claims));

    let jwk = &header["jwk"];
    assert_eq!(jwk["kty"], "EC");
    assert_eq!(jwk["crv"], "P-256");
    assert!(jwk.get("d").is_none(), "the private key is in the proof");
    let mut point = vec![4];
    point.extend(decode(jwk["x"].as_str().unwrap()));
    point.extend(decode(jwk["y"].as_str().unwrap()));
    UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, point)
        .verify(signed.as_bytes(), &decode(signature))
        .expect("a proof signed with its key");
    (header, claims)
}

fn dpop_config(server: &WebServer) -> FlowConfig {
    let mut cfg = config(
        server,
        Flow::Paste {
            auth_url: "https://auth.example/authorize".into(),
            redirect_uri: "https://auth.example/callback".into(),
        },
    );
    cfg.dpop = true;
    cfg
}

#[tokio::test]
async fn dpop_login_proves_token_requests_with_one_key() {
    let server = WebServer::start(vec![token_reply(), token_reply()]).await;
    let cfg = dpop_config(&server);
    let Login::Paste(login) = flow::start(&cfg).await.unwrap() else {
        panic!("expected a paste login");
    };
    let token = login.finish("the-code").await.unwrap();
    let key = token.dpop().expect("a key with the tokens").encode();
    assert!(!format!("{token:?}").contains(&key));

    let refreshed = flow::refresh(&cfg, "rt-1", Some(DpopKey::decode(&key).unwrap()))
        .await
        .unwrap();
    assert_eq!(refreshed.dpop().unwrap().encode(), key);

    let requests = server.requests();
    let (header, claims) = checked_proof(&requests[0]);
    assert_eq!(header["typ"], "dpop+jwt");
    assert_eq!(header["alg"], "ES256");
    assert_eq!(claims["htm"], "POST");
    assert_eq!(claims["htu"], server.url("/token").as_str());
    assert!(claims["iat"].as_u64().unwrap() > 1_700_000_000);
    assert!(claims.get("nonce").is_none());
    // The code by its hash, as Google wants it.
    let hash = URL_SAFE_NO_PAD.encode(digest(&SHA256, b"the-code"));
    assert_eq!(claims["jti"], hash.as_str());

    let (again, refresh) = checked_proof(&requests[1]);
    assert_eq!(again["jwk"], header["jwk"]);
    assert_ne!(refresh["jti"], claims["jti"]);
    assert_eq!(refresh["jti"].as_str().unwrap().len(), 36);
}

#[tokio::test]
async fn dpop_proof_is_sent_again_with_the_nonce_asked_for() {
    let refused = json!({"error": "use_dpop_nonce"});
    let server = WebServer::serve(vec![
        Reply {
            header: Some(("DPoP-Nonce", "n-1")),
            ..Reply::json(400, &refused)
        },
        Reply::json(200, &token_reply().1),
        // Without a nonce to go on with, the refusal stands.
        Reply::json(400, &refused),
    ])
    .await;
    let cfg = dpop_config(&server);

    let key = DpopKey::generate().unwrap();
    let token = flow::refresh(&cfg, "rt-0", Some(key)).await.unwrap();
    assert_eq!(token.access_token().secret(), "at-1");
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let (first, second) = (checked_proof(&requests[0]), checked_proof(&requests[1]));
    assert!(first.1.get("nonce").is_none());
    assert_eq!(second.1["nonce"], "n-1");
    assert_eq!(second.0["jwk"], first.0["jwk"]);
    assert_eq!(requests[1].body, requests[0].body);

    let key = DpopKey::generate().unwrap();
    let err = flow::refresh(&cfg, "rt-0", Some(key)).await.unwrap_err();
    assert!(err.to_string().contains("use_dpop_nonce"), "{err}");
    assert_eq!(server.requests().len(), 3);
}

#[test]
fn dpop_key_that_is_not_one_is_refused_without_showing_it() {
    for text in ["not base64 !", "c2VjcmV0LWtleQ=="] {
        let err = DpopKey::decode(text).unwrap_err().to_string();
        assert_eq!(err, "invalid login key");
    }
}

#[tokio::test]
async fn token_response_that_does_not_parse_is_not_shown() {
    let (status, mut reply) = token_reply();
    reply["expires_in"] = json!("at-2");
    let server = WebServer::start(vec![(status, reply)]).await;
    let cfg = config(
        &server,
        Flow::Device {
            device_url: server.url("/device"),
        },
    );
    let err = flow::refresh(&cfg, "rt-0", None)
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(err, "invalid token response: unexpected `expires_in`");
}

#[tokio::test]
async fn http_json_body_converts_form_fields() {
    let server = WebServer::start(vec![(400, json!({"error": "invalid_grant"}))]).await;
    let http = HttpClient::new(BodyFormat::Json).unwrap();
    let resp = http
        .call(form_request(&server.url("/token")))
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);

    let req = &server.requests()[0];
    assert_eq!(req.header("content-type"), Some("application/json"));
    assert_eq!(
        req.json(),
        json!({"grant_type": "refresh_token", "scope": "a b", "x": "&"})
    );
}

fn anthropic(server: &WebServer) -> Anthropic {
    Anthropic::new(anthropic_flow(server))
}

fn anthropic_flow(server: &WebServer) -> FlowConfig {
    FlowConfig {
        client_id: "cid".into(),
        client_secret: None,
        token_url: server.url("/token"),
        scopes: vec!["a".into()],
        auth_params: vec![],
        verifier_as_state: true,
        body: BodyFormat::Json,
        dpop: false,
        flow: Flow::Paste {
            auth_url: "https://auth.example/authorize".into(),
            redirect_uri: "https://auth.example/callback".into(),
        },
    }
}

fn write_private(path: &Path, contents: &str) {
    std::fs::write(path, contents).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

fn tokens(access: &str, refresh: &str, expires_at: u64) -> String {
    format!(
        "[anthropic]\naccess_token = \"{access}\"\nrefresh_token = \"{refresh}\"\nexpires_at = {expires_at}\n"
    )
}

fn far_future() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 86_400
}

#[test]
fn provider_names_round_trip() {
    assert_eq!(
        "Anthropic".parse::<OAuthProvider>(),
        Ok(OAuthProvider::Anthropic)
    );
    assert_eq!(OAuthProvider::Anthropic.to_string(), "anthropic");
    assert_eq!(
        OAuthProvider::from_adapter(AdapterKind::Anthropic),
        Some(OAuthProvider::Anthropic)
    );
    assert_eq!(OAuthProvider::from_adapter(AdapterKind::OpenAI), None);
    let err = "openai".parse::<OAuthProvider>().unwrap_err();
    assert!(err.contains("expected anthropic, google"), "{err}");

    assert_eq!("google".parse(), Ok(OAuthProvider::Google));
    assert_eq!(OAuthProvider::Google.label(), "Google AI plan login");
    // Only the Interactions API serves a plan.
    assert_eq!(
        OAuthProvider::from_adapter(AdapterKind::GeminiIx),
        Some(OAuthProvider::Google)
    );
    assert_eq!(OAuthProvider::from_adapter(AdapterKind::Gemini), None);
}

#[test]
fn store_load_validates_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("oauth.toml");
    let store = OAuthStore::load(&path).unwrap();
    assert!(store.providers().is_empty());

    write_private(&path, "[openai]\naccess_token = \"x\"\n");
    let err = OAuthStore::load(&path).unwrap_err().to_string();
    assert!(err.contains("unknown field"), "{err}");

    write_private(&path, "[anthropic]\naccess_token = \"x\"\nfoo = 1\n");
    let err = OAuthStore::load(&path).unwrap_err().to_string();
    assert!(err.contains("unknown field"), "{err}");

    // Without the token on the line.
    write_private(&path, "[anthropic]\naccess_token = tok-SECRET\n");
    let err = OAuthStore::load(&path).unwrap_err().to_string();
    assert!(err.contains("line 2, column 16"), "{err}");
    assert!(!err.contains("SECRET"), "{err}");

    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let err = OAuthStore::load(&path).unwrap_err().to_string();
    assert!(err.contains("chmod 600"), "{err}");
}

#[tokio::test]
async fn store_saves_login_and_logout_removes_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kluis/oauth.toml");
    let server = WebServer::start(vec![token_reply()]).await;
    let store = OAuthStore::load(&path)
        .unwrap()
        .with_anthropic(anthropic(&server));

    let login = store.start_login(OAuthProvider::Anthropic).await.unwrap();
    let Login::Paste(login) = login else {
        panic!("expected a paste login");
    };
    let token = login.finish("the-code").await.unwrap();
    store
        .finish_login(OAuthProvider::Anthropic, &token)
        .await
        .unwrap();
    assert!(store.is_logged_in(OAuthProvider::Anthropic));

    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let reloaded = OAuthStore::load(&path).unwrap();
    assert_eq!(reloaded.providers(), vec![OAuthProvider::Anthropic]);
    assert_eq!(
        reloaded
            .access_token(OAuthProvider::Anthropic)
            .await
            .unwrap(),
        "at-1"
    );
    assert!(!format!("{reloaded:?}").contains("at-1"));

    assert!(store.logout(OAuthProvider::Anthropic).await.unwrap());
    assert!(!path.exists());
    assert!(!store.logout(OAuthProvider::Anthropic).await.unwrap());
    let err = store
        .access_token(OAuthProvider::Anthropic)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("not logged in to anthropic"), "{err}");
}

#[tokio::test]
async fn store_saves_the_dpop_key_and_refreshes_with_it() {
    let (status, mut short) = token_reply();
    short["expires_in"] = json!(1);
    let server = WebServer::start(vec![(status, short), token_reply()]).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("oauth.toml");
    let flow = FlowConfig {
        dpop: true,
        ..anthropic_flow(&server)
    };
    let store = OAuthStore::load(&path)
        .unwrap()
        .with_anthropic(Anthropic::new(flow));

    let provider = OAuthProvider::Anthropic;
    let Login::Paste(login) = store.start_login(provider).await.unwrap() else {
        panic!("expected a paste login");
    };
    let token = login.finish("the-code").await.unwrap();
    store.finish_login(provider, &token).await.unwrap();
    let key = token.dpop().unwrap().encode();
    let saved = |path: &Path| std::fs::read_to_string(path).unwrap();
    assert!(saved(&path).contains(&format!("dpop_key = \"{key}\"")));
    assert!(!format!("{store:?}").contains(&key));

    // About to expire: the next use renews the token, with the same key.
    assert_eq!(store.access_token(provider).await.unwrap(), "at-1");
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].json()["grant_type"], "refresh_token");
    let (login, refresh) = (checked_proof(&requests[0]), checked_proof(&requests[1]));
    assert_eq!(refresh.0["jwk"], login.0["jwk"]);
    assert!(saved(&path).contains(&format!("dpop_key = \"{key}\"")));
}

#[tokio::test]
async fn store_refreshes_expired_token_once() {
    let server = WebServer::start(vec![token_reply()]).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("oauth.toml");
    write_private(&path, &tokens("at-0", "rt-0", 1));
    let store = OAuthStore::load(&path)
        .unwrap()
        .with_anthropic(anthropic(&server));

    let (a, b) = tokio::join!(
        store.access_token(OAuthProvider::Anthropic),
        store.access_token(OAuthProvider::Anthropic)
    );
    assert_eq!(a.unwrap(), "at-1");
    assert_eq!(b.unwrap(), "at-1");

    let reqs = server.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].json()["refresh_token"], "rt-0");
    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(saved.contains("refresh_token = \"rt-1\""), "{saved}");
    assert!(!saved.contains("expires_at = 1\n"), "{saved}");
}

#[tokio::test]
async fn store_keeps_a_token_that_still_works_when_refreshing_fails() {
    let server = WebServer::start(vec![(503, json!({})), (503, json!({}))]).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("oauth.toml");
    // About to expire, not expired.
    write_private(&path, &tokens("at-0", "rt-0", far_future() - 86_400 + 120));
    let store = OAuthStore::load(&path)
        .unwrap()
        .with_anthropic(anthropic(&server));
    let token = store.access_token(OAuthProvider::Anthropic).await;
    assert_eq!(token.unwrap(), "at-0");

    // Expired, the failure shows.
    write_private(&path, &tokens("at-0", "rt-0", 1));
    let store = OAuthStore::load(&path)
        .unwrap()
        .with_anthropic(anthropic(&server));
    let err = store.access_token(OAuthProvider::Anthropic).await;
    assert!(err.is_err());
    assert_eq!(server.requests().len(), 2);
}

#[tokio::test]
async fn store_uses_token_refreshed_by_another_process() {
    let server = WebServer::start(vec![]).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("oauth.toml");
    write_private(&path, &tokens("at-0", "rt-0", 1));
    let store = OAuthStore::load(&path)
        .unwrap()
        .with_anthropic(anthropic(&server));

    write_private(&path, &tokens("at-disk", "rt-disk", far_future()));
    let token = store.access_token(OAuthProvider::Anthropic).await.unwrap();
    assert_eq!(token, "at-disk");
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn store_reports_expired_login() {
    let server = WebServer::start(vec![(400, json!({"error": "invalid_grant"}))]).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("oauth.toml");
    write_private(&path, &tokens("at-0", "rt-0", 1));
    let store = OAuthStore::load(&path)
        .unwrap()
        .with_anthropic(anthropic(&server));

    let err = store
        .access_token(OAuthProvider::Anthropic)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("anthropic login expired"), "{err}");
    assert!(store.is_logged_in(OAuthProvider::Anthropic));
}

/// A store logged in to Anthropic with `access_token`, valid for a day.
fn logged_in(dir: &Path, access_token: &str) -> Arc<OAuthStore> {
    let path = dir.join("oauth.toml");
    write_private(&path, &tokens(access_token, "rt", far_future()));
    Arc::new(OAuthStore::load(&path).unwrap())
}

fn anthropic_env_set() -> bool {
    std::env::var_os("ANTHROPIC_API_KEY").is_some_and(|v| !v.is_empty())
}

#[tokio::test]
async fn oauth_login_overrides_anthropic_api_key() {
    if anthropic_env_set() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let auth = AuthConfig::parse(
        "[anthropic]\napi_key = \"sk-ignored\"\nendpoint = \"http://127.0.0.1:9/v1\"\n",
    )
    .unwrap()
    .with_oauth(logged_in(dir.path(), "at-1"));
    let source = auth.credential_source(AdapterKind::Anthropic);
    assert_eq!(source, CredentialSource::Login(OAuthProvider::Anthropic));
    assert_eq!(source.to_string(), "Claude Pro/Max login");
    let client = auth.client().unwrap();

    let target = client
        .resolve_service_target("claude-sonnet-4-5")
        .await
        .unwrap();
    let AuthData::RequestOverride { url, headers } = target.auth else {
        panic!("expected a request override, got {:?}", target.auth);
    };
    assert_eq!(url, "http://127.0.0.1:9/v1/messages");
    let header = |name: &str| {
        headers
            .iter()
            .find(|(k, _)| *k == name)
            .map(|(_, v)| v.clone())
    };
    assert_eq!(header("authorization").as_deref(), Some("Bearer at-1"));
    assert!(header("anthropic-beta")
        .unwrap()
        .contains("oauth-2025-04-20"));
    assert!(header("user-agent").unwrap().starts_with("claude-cli/"));
    assert_eq!(header("x-app").as_deref(), Some("cli"));
    assert!(header("anthropic-version").is_some());
    assert!(header("x-api-key").is_none());
}

#[tokio::test]
async fn oauth_login_leaves_other_adapters_alone() {
    let dir = tempfile::tempdir().unwrap();
    let auth = AuthConfig::parse("[mistral]\napi_key = \"sk-mistral\"\n")
        .unwrap()
        .with_oauth(logged_in(dir.path(), "at-1"));
    let client = auth.client().unwrap();

    let target = client
        .resolve_service_target("mistral::mistral-small")
        .await
        .unwrap();
    assert_eq!(target.auth.single_key_value().unwrap(), "sk-mistral");
}

#[tokio::test]
async fn oauth_login_adds_adapter_and_reports_expiry() {
    if anthropic_env_set() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let auth = AuthConfig::default();
    assert!(!auth.configured_adapters().contains(&AdapterKind::Anthropic));

    let server = WebServer::start(vec![(400, json!({"error": "invalid_grant"}))]).await;
    let path = dir.path().join("oauth.toml");
    write_private(&path, &tokens("at-0", "rt-0", 1));
    let store = OAuthStore::load(&path)
        .unwrap()
        .with_anthropic(anthropic(&server));
    let auth = auth.with_oauth(Arc::new(store));
    assert!(!auth.is_empty());
    assert!(auth.configured_adapters().contains(&AdapterKind::Anthropic));

    let err = auth
        .client()
        .unwrap()
        .resolve_service_target("claude-sonnet-4-5")
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("anthropic login expired"), "{err}");
}

#[tokio::test]
async fn oauth_login_lists_models() {
    if anthropic_env_set() {
        return;
    }
    let server = WebServer::start(vec![(
        200,
        json!({"data": [{"id": "claude-sonnet-4-5"}, {"id": "claude-opus-4-1"}]}),
    )])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let auth = AuthConfig::parse(&format!(
        "[anthropic]\nendpoint = \"{}\"\n",
        server.url("/v1")
    ))
    .unwrap()
    .with_oauth(logged_in(dir.path(), "at-1"));
    let agent = Agent::with_client(auth.client().unwrap(), "claude-sonnet-4-5")
        .with_oauth(auth.oauth_logins());

    let list = agent.list_models(&[AdapterKind::Anthropic]).await;
    assert!(list.errors.is_empty(), "{:?}", list.errors);
    let ids: Vec<_> = list.models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, ["claude-opus-4-1", "claude-sonnet-4-5"]);
    assert!(list.models.iter().all(|m| m.provider == "anthropic"));

    let req = &server.requests()[0];
    assert_eq!(req.method, "GET");
    assert_eq!(req.path, "/v1/models?limit=1000");
    assert_eq!(req.header("authorization"), Some("Bearer at-1"));
    assert!(req
        .header("anthropic-beta")
        .unwrap()
        .contains("oauth-2025-04-20"));
    assert_eq!(req.header("x-api-key"), None);
}

/// Send one prompt with `system` through `auth` to `server` and return the
/// request body; the fake server does not stream, so the prompt fails.
async fn sent_system(auth: AuthConfig, server: &WebServer) -> Value {
    // Only the first request matters: the server cannot answer it as a
    // stream, and retrying would wait half a minute for nothing.
    let no_retry = RetryPolicy {
        max_retries: 0,
        ..RetryPolicy::default()
    };
    let mut agent = Agent::with_client(auth.client().unwrap(), "claude-sonnet-4-5")
        .with_oauth(auth.oauth_logins())
        .with_retry(no_retry)
        .with_system("own prompt");
    let _ = agent.prompt("hi", |_| {}).await;
    server.requests()[0].json()["system"].clone()
}

#[tokio::test]
async fn oauth_login_prefixes_system_prompt() {
    if anthropic_env_set() {
        return;
    }
    let server = WebServer::start(vec![(200, json!({}))]).await;
    let dir = tempfile::tempdir().unwrap();
    let auth = AuthConfig::parse(&format!(
        "[anthropic]\nendpoint = \"{}\"\n",
        server.url("/v1")
    ))
    .unwrap()
    .with_oauth(logged_in(dir.path(), "at-1"));

    let system = sent_system(auth, &server).await;
    assert_eq!(
        system[0]["text"],
        "You are Claude Code, Anthropic's official CLI for Claude."
    );
    assert!(system[0].get("cache_control").is_none());
    assert_eq!(system[1]["text"], "own prompt");
    assert_eq!(system[1]["cache_control"], json!({"type": "ephemeral"}));
    assert_eq!(system.as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn api_key_keeps_system_prompt() {
    if anthropic_env_set() {
        return;
    }
    let server = WebServer::start(vec![(200, json!({}))]).await;
    let auth = AuthConfig::parse(&format!(
        "[anthropic]\napi_key = \"sk-ant\"\nendpoint = \"{}\"\n",
        server.url("/v1")
    ))
    .unwrap();

    let system = sent_system(auth, &server).await;
    assert_eq!(system.as_array().unwrap().len(), 1);
    assert_eq!(system[0]["text"], "own prompt");
    assert_eq!(system[0]["cache_control"], json!({"type": "ephemeral"}));
}

const PLAN_SCOPE: &str = "https://www.googleapis.com/auth/generative-language.peruserquota";

#[tokio::test]
async fn google_login_needs_an_oauth_client() {
    let dir = tempfile::tempdir().unwrap();
    let store = OAuthStore::load(dir.path().join("oauth.toml")).unwrap();
    let err = store.start_login(OAuthProvider::Google).await.unwrap_err();
    assert!(err.to_string().contains("`client_id` under [google]"));
}

#[tokio::test]
async fn google_login_opens_the_consent_page_for_the_plan() {
    let dir = tempfile::tempdir().unwrap();
    let store = OAuthStore::load(dir.path().join("oauth.toml"))
        .unwrap()
        .with_google(Google::new("cid".into(), Some("s3cret".into())));
    let Login::Callback(login) = store.start_login(OAuthProvider::Google).await.unwrap() else {
        panic!("expected a callback login");
    };
    let url = login.url();
    assert!(
        url.starts_with("https://accounts.google.com/o/oauth2/v2/auth?"),
        "{url}"
    );
    assert_eq!(query(url, "client_id").as_deref(), Some("cid"));
    assert!(query(url, "scope").unwrap().ends_with(PLAN_SCOPE), "{url}");
    assert_eq!(query(url, "code_challenge_method").as_deref(), Some("S256"));
    assert_eq!(
        query(url, "redirect_uri"),
        Some(format!("http://127.0.0.1:{}/oauth2callback", login.port()))
    );
    assert!(!url.contains("s3cret"), "{url}");
}

#[tokio::test]
async fn google_login_is_proven_and_saved_with_its_key() {
    let server = WebServer::start(vec![token_reply()]).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("oauth.toml");
    let flow = FlowConfig {
        dpop: true,
        ..config(
            &server,
            Flow::Callback {
                auth_url: "https://auth.example/authorize".into(),
                port: 0,
                path: "/oauth2callback".into(),
            },
        )
    };
    let google = Google::with_flow(flow).with_models(vec!["gemini-4-x".into()]);
    let store = OAuthStore::load(&path).unwrap().with_google(google);

    let provider = OAuthProvider::Google;
    let Login::Callback(login) = store.start_login(provider).await.unwrap() else {
        panic!("expected a callback login");
    };
    let (port, state) = (login.port(), query(login.url(), "state").unwrap());
    let browser = tokio::spawn(async move {
        browse(port, &format!("/oauth2callback?code=c-1&state={state}")).await
    });
    let token = login.finish().await.unwrap();
    browser.await.unwrap();
    store.finish_login(provider, &token).await.unwrap();

    checked_proof(&server.requests()[0]);
    let saved = std::fs::read_to_string(&path).unwrap();
    assert!(saved.starts_with("[google]\n"), "{saved}");
    assert!(saved.contains("dpop_key = "), "{saved}");
    assert_eq!(store.providers(), vec![provider]);

    // Requests go to the plan of the user, with the token alone.
    let AuthData::RequestOverride { url, headers } = store.auth_data(provider, None).await.unwrap()
    else {
        panic!("expected a request override");
    };
    assert_eq!(
        url,
        "https://generativelanguage.googleapis.com/v1beta/interactions:createPerUserQuota"
    );
    let headers: Vec<_> = headers.iter().collect();
    assert_eq!(headers.len(), 1);
    assert_eq!(headers[0].0, "authorization");
    assert_eq!(headers[0].1, "Bearer at-1");
    let auth = store.auth_data(provider, Some("http://127.0.0.1:9/v1/"));
    let AuthData::RequestOverride { url, .. } = auth.await.unwrap() else {
        panic!("expected a request override");
    };
    assert_eq!(url, "http://127.0.0.1:9/v1/interactions:createPerUserQuota");

    // No endpoint lists the models of a plan: they are the ones given.
    assert_eq!(store.models(provider, None).await.unwrap(), ["gemini-4-x"]);
    assert!(store.logout(provider).await.unwrap());
    assert!(!path.exists());
}

fn gemini_env_set() -> bool {
    std::env::var_os("GEMINI_API_KEY").is_some_and(|v| !v.is_empty())
}

/// `auth` with a Google login saved under `dir`, valid for a day.
fn with_google_login(auth: AuthConfig, dir: &Path) -> AuthConfig {
    let path = dir.join("oauth.toml");
    let saved = format!(
        "[google]\naccess_token = \"at-g\"\nrefresh_token = \"rt\"\nexpires_at = {}\n",
        far_future()
    );
    write_private(&path, &saved);
    let store = auth.oauth_store(&path).unwrap();
    auth.with_oauth(Arc::new(store))
}

#[tokio::test]
async fn google_login_serves_the_interactions_api_next_to_the_key() {
    if gemini_env_set() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let auth = AuthConfig::parse(concat!(
        "[gemini]\napi_key = \"sk-gemini\"\nendpoint = \"http://127.0.0.1:9/v1\"\n",
        "[google]\nclient_id = \"cid\"\n",
        "models = [\"gemini-4-hydrogen\", \"gemini-3.5-flash-lite\"]\n",
    ))
    .unwrap();
    let key_only = auth.configured_adapters();
    assert!(!key_only.contains(&AdapterKind::GeminiIx), "{key_only:?}");

    let auth = with_google_login(auth, dir.path());
    let adapters = auth.configured_adapters();
    assert!(adapters.contains(&AdapterKind::Gemini), "{adapters:?}");
    assert!(adapters.contains(&AdapterKind::GeminiIx), "{adapters:?}");
    let source = auth.credential_source(AdapterKind::GeminiIx);
    assert_eq!(source, CredentialSource::Login(OAuthProvider::Google));
    assert_eq!(source.to_string(), "Google AI plan login");
    assert_eq!(
        auth.credential_source(AdapterKind::Gemini),
        CredentialSource::AuthToml
    );

    // The plan serves the Interactions API, at the endpoint of `[gemini]`.
    let client = auth.client().unwrap();
    let plan = client.resolve_service_target("gemini-4-hydrogen").await;
    let AuthData::RequestOverride { url, headers } = plan.unwrap().auth else {
        panic!("expected a request override");
    };
    assert_eq!(url, "http://127.0.0.1:9/v1/interactions:createPerUserQuota");
    let authorization = headers.iter().find(|(name, _)| *name == "authorization");
    assert_eq!(authorization.unwrap().1, "Bearer at-g");
    // The key goes on serving the other models.
    let keyed = client.resolve_service_target("gemini-3.5-flash").await;
    assert_eq!(keyed.unwrap().auth.single_key_value().unwrap(), "sk-gemini");

    // The models of `[google]`, named so that they reach the plan.
    let agent = Agent::with_client(client, "gemini-4-hydrogen").with_oauth(auth.oauth_logins());
    let list = agent.list_models(&[AdapterKind::GeminiIx]).await;
    assert!(list.errors.is_empty(), "{:?}", list.errors);
    let ids: Vec<_> = list.models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(
        ids,
        ["gemini_ix::gemini-3.5-flash-lite", "gemini-4-hydrogen"]
    );
}

/// Send one prompt to `gemini-4-hydrogen` through `auth` and return the
/// request the fake server got last; it does not stream, so the prompt
/// fails.
async fn sent_to_gemini(auth: AuthConfig, server: &WebServer) -> common::web::Request {
    let no_retry = RetryPolicy {
        max_retries: 0,
        ..RetryPolicy::default()
    };
    let mut agent = Agent::with_client(auth.client().unwrap(), "gemini-4-hydrogen")
        .with_oauth(auth.oauth_logins())
        .with_retry(no_retry);
    let _ = agent.prompt("hi", |_| {}).await;
    server.requests().pop().unwrap()
}

#[tokio::test]
async fn google_login_asks_the_plan_not_to_keep_the_turns() {
    if gemini_env_set() {
        return;
    }
    let server = WebServer::start(vec![(200, json!({})), (200, json!({}))]).await;
    let dir = tempfile::tempdir().unwrap();
    let toml = format!(
        "[gemini]\napi_key = \"sk-gemini\"\nendpoint = \"{}\"\n",
        server.url("/v1")
    );

    let auth = with_google_login(AuthConfig::parse(&toml).unwrap(), dir.path());
    let req = sent_to_gemini(auth, &server).await;
    assert_eq!(req.path, "/v1/interactions:createPerUserQuota");
    assert_eq!(req.header("authorization"), Some("Bearer at-g"));
    assert_eq!(req.header("x-goog-api-key"), None);
    let body = req.json();
    assert_eq!(body["model"], "gemini-4-hydrogen");
    assert_eq!(body["store"], false);
    assert_eq!(body["stream"], true);

    // With the key, the request is the one genai makes.
    let req = sent_to_gemini(AuthConfig::parse(&toml).unwrap(), &server).await;
    assert_eq!(req.path, "/v1/interactions");
    assert_eq!(req.header("x-goog-api-key"), Some("sk-gemini"));
    assert_eq!(req.json()["store"], true);
}
