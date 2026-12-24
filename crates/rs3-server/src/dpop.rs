use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use p256::ecdsa::{signature::hazmat::PrehashVerifier, Signature, VerifyingKey};
use p256::EncodedPoint;
use serde_json::Value;
use sha2::{Digest, Sha256};

const DPOP_MAX_CLOCK_SKEW_SECONDS: i64 = 300;

pub struct DpopProof {
    pub thumbprint: String,
    pub jti: String,
}

pub enum DpopFailure {
    Missing,
    Invalid,
    KeyMismatch,
    RequestMismatch,
    TokenMismatch,
    TimeWindow,
}

impl DpopFailure {
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Missing | Self::Invalid => "invalid_proof",
            Self::KeyMismatch => "key_mismatch",
            Self::RequestMismatch => "request_mismatch",
            Self::TokenMismatch => "token_mismatch",
            Self::TimeWindow => "time_window",
        }
    }
}

pub fn normalize_htu(url: &str) -> Option<String> {
    let mut parsed = url::Url::parse(url).ok()?;
    parsed.set_fragment(None);
    parsed.set_query(None);
    Some(parsed.to_string())
}

pub fn verify_dpop_proof(
    proof: Option<&str>,
    method: &str,
    url: &str,
    now_epoch_seconds: i64,
    expected_thumbprint: Option<&str>,
    expected_access_token: Option<&str>,
) -> Result<DpopProof, DpopFailure> {
    let Some(proof) = proof.map(str::trim).filter(|v| !v.is_empty()) else {
        return Err(DpopFailure::Missing);
    };
    let parts: Vec<&str> = proof.split('.').collect();
    if parts.len() != 3 || parts.iter().any(|p| p.is_empty()) {
        return Err(DpopFailure::Invalid);
    }
    let header = decode_json(parts[0]).ok_or(DpopFailure::Invalid)?;
    let payload = decode_json(parts[1]).ok_or(DpopFailure::Invalid)?;
    if header.get("typ").and_then(Value::as_str) != Some("dpop+jwt")
        || header.get("alg").and_then(Value::as_str) != Some("ES256")
    {
        return Err(DpopFailure::Invalid);
    }
    let jwk = header.get("jwk").ok_or(DpopFailure::Invalid)?;
    if jwk.get("d").is_some() {
        return Err(DpopFailure::Invalid);
    }
    let thumbprint = jwk_thumbprint(jwk).ok_or(DpopFailure::Invalid)?;
    if expected_thumbprint.is_some_and(|expected| expected != thumbprint) {
        return Err(DpopFailure::KeyMismatch);
    }
    let htm = payload.get("htm").and_then(Value::as_str).unwrap_or("");
    if htm.to_uppercase() != method.to_uppercase() {
        return Err(DpopFailure::RequestMismatch);
    }
    let htu = payload.get("htu").and_then(Value::as_str).unwrap_or("");
    let normalized = normalize_htu(url).ok_or(DpopFailure::Invalid)?;
    if htu != normalized {
        return Err(DpopFailure::RequestMismatch);
    }
    if let Some(token) = expected_access_token {
        let expected_ath = URL_SAFE_NO_PAD.encode(Sha256::digest(token.as_bytes()));
        if payload.get("ath").and_then(Value::as_str) != Some(expected_ath.as_str()) {
            return Err(DpopFailure::TokenMismatch);
        }
    }
    let signature = URL_SAFE_NO_PAD
        .decode(parts[2])
        .map_err(|_| DpopFailure::Invalid)?;
    if URL_SAFE_NO_PAD.encode(&signature) != parts[2] {
        return Err(DpopFailure::Invalid);
    }
    let verifying = verifying_key(jwk).ok_or(DpopFailure::Invalid)?;
    let sig = Signature::from_slice(&signature).map_err(|_| DpopFailure::Invalid)?;
    let hash = Sha256::digest(format!("{}.{}", parts[0], parts[1]).as_bytes());
    verifying
        .verify_prehash(&hash, &sig)
        .map_err(|_| DpopFailure::Invalid)?;
    let iat = payload
        .get("iat")
        .and_then(Value::as_i64)
        .ok_or(DpopFailure::Invalid)?;
    if (now_epoch_seconds - iat).abs() > DPOP_MAX_CLOCK_SKEW_SECONDS {
        return Err(DpopFailure::TimeWindow);
    }
    let jti = payload
        .get("jti")
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
        .ok_or(DpopFailure::Invalid)?
        .to_string();
    Ok(DpopProof { thumbprint, jti })
}

fn decode_json(part: &str) -> Option<Value> {
    let bytes = URL_SAFE_NO_PAD.decode(part).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn jwk_thumbprint(jwk: &Value) -> Option<String> {
    let crv = jwk.get("crv")?.as_str()?;
    let kty = jwk.get("kty")?.as_str()?;
    let x = jwk.get("x")?.as_str()?;
    let y = jwk.get("y")?.as_str()?;
    if kty != "EC" || crv != "P-256" {
        return None;
    }
    let canonical = format!(r#"{{"crv":"{crv}","kty":"{kty}","x":"{x}","y":"{y}"}}"#);
    Some(URL_SAFE_NO_PAD.encode(Sha256::digest(canonical.as_bytes())))
}

fn verifying_key(jwk: &Value) -> Option<VerifyingKey> {
    let x = URL_SAFE_NO_PAD.decode(jwk.get("x")?.as_str()?).ok()?;
    let y = URL_SAFE_NO_PAD.decode(jwk.get("y")?.as_str()?).ok()?;
    if x.len() != 32 || y.len() != 32 {
        return None;
    }
    let mut uncompressed = [0u8; 65];
    uncompressed[0] = 0x04;
    uncompressed[1..33].copy_from_slice(&x);
    uncompressed[33..].copy_from_slice(&y);
    let point = EncodedPoint::from_bytes(uncompressed).ok()?;
    VerifyingKey::from_encoded_point(&point).ok()
}
