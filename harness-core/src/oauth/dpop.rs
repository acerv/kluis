// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Andrea Cervesato <andrea.cervesato@linux.dev>

//! Proof that a token request comes from the login the tokens were issued
//! to (DPoP, RFC 9449).

use std::fmt;

use aws_lc_rs::digest::{digest, SHA256};
use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use serde_json::json;
use uuid::Uuid;

use super::now;
use crate::Error;

/// P-256 key the tokens of a login are bound to.
pub struct DpopKey {
    pair: EcdsaKeyPair,
    /// The key as PKCS#8, as [`Self::encode`] saves it.
    pkcs8: Vec<u8>,
}

impl fmt::Debug for DpopKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DpopKey(REDACTED)")
    }
}

impl DpopKey {
    /// A new key, for a new login.
    pub fn generate() -> Result<Self, Error> {
        let pkcs8 =
            EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &SystemRandom::new())
                .map_err(|_| "cannot create a login key")?;
        Self::from_pkcs8(pkcs8.as_ref().to_vec())
    }

    /// The key [`Self::encode`] wrote.
    pub fn decode(text: &str) -> Result<Self, Error> {
        // Neither error shows the key.
        let pkcs8 = STANDARD.decode(text).map_err(|_| "invalid login key")?;
        Self::from_pkcs8(pkcs8)
    }

    fn from_pkcs8(pkcs8: Vec<u8>) -> Result<Self, Error> {
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &pkcs8)
            .map_err(|_| "invalid login key")?;
        Ok(Self { pair, pkcs8 })
    }

    /// The key as text, to save it with the tokens.
    pub fn encode(&self) -> String {
        STANDARD.encode(&self.pkcs8)
    }

    /// Proof for a `method` request to `url`, which has no query.
    ///
    /// `code` is the authorization code the request exchanges: Google wants
    /// its hash as the identifier of the proof, which is random otherwise.
    /// `nonce` is the one the server asked for.
    pub fn proof(
        &self,
        method: &str,
        url: &str,
        code: Option<&str>,
        nonce: Option<&str>,
    ) -> Result<String, Error> {
        // An uncompressed point: 0x04, then X and Y of 32 bytes each.
        let (x, y) = self.pair.public_key().as_ref()[1..].split_at(32);
        let header = json!({
            "typ": "dpop+jwt",
            "alg": "ES256",
            "jwk": {"kty": "EC", "crv": "P-256", "x": encode(x), "y": encode(y)},
        });
        let jti = match code {
            Some(code) => encode(digest(&SHA256, code.as_bytes()).as_ref()),
            None => Uuid::new_v4().to_string(),
        };
        let mut claims = json!({"jti": jti, "htm": method, "htu": url, "iat": now()});
        if let Some(nonce) = nonce {
            claims["nonce"] = nonce.into();
        }
        let mut proof = format!(
            "{}.{}",
            encode(header.to_string().as_bytes()),
            encode(claims.to_string().as_bytes())
        );
        let signature = self
            .pair
            .sign(&SystemRandom::new(), proof.as_bytes())
            .map_err(|_| "cannot sign the login proof")?;
        proof.push('.');
        proof.push_str(&encode(signature.as_ref()));
        Ok(proof)
    }
}

fn encode(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}
