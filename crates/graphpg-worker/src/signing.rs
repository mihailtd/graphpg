//! Standard Webhooks HMAC-SHA256 signing and verification.

use base64::Engine;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

fn decode_secret(secret: &str) -> Vec<u8> {
    if let Some(rest) = secret.strip_prefix("whsec_") {
        if let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(rest) {
            return decoded;
        }
    }
    secret.as_bytes().to_vec()
}

/// Computes `v1,<base64(HMAC-SHA256(key, "{id}.{timestamp}.{body}"))>`.
pub fn sign_webhook(secret: &str, id: &str, timestamp: i64, body: &[u8]) -> String {
    let key = decode_secret(secret);
    let mut mac = HmacSha256::new_from_slice(&key).expect("HMAC accepts keys of any size");
    mac.update(id.as_bytes());
    mac.update(b".");
    mac.update(timestamp.to_string().as_bytes());
    mac.update(b".");
    mac.update(body);
    let sig = mac.finalize().into_bytes();
    format!(
        "v1,{}",
        base64::engine::general_purpose::STANDARD.encode(sig)
    )
}

/// Verifies a `webhook-signature` header value (space-separated `v1,<base64>` entries).
pub fn verify_webhook(secret: &str, id: &str, timestamp: i64, body: &[u8], header: &str) -> bool {
    let key = decode_secret(secret);
    let mut signed = Vec::with_capacity(id.len() + 24 + body.len());
    signed.extend_from_slice(id.as_bytes());
    signed.push(b'.');
    signed.extend_from_slice(timestamp.to_string().as_bytes());
    signed.push(b'.');
    signed.extend_from_slice(body);

    for part in header.split_whitespace() {
        let Some(b64) = part.strip_prefix("v1,") else {
            continue;
        };
        let Ok(expected) = base64::engine::general_purpose::STANDARD.decode(b64) else {
            continue;
        };
        let mut mac = HmacSha256::new_from_slice(&key).expect("HMAC accepts keys of any size");
        mac.update(&signed);
        if mac.verify_slice(&expected).is_ok() {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_standard_webhooks_signature() {
        let secret = "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw";
        let body = br#"{"target":"post_visit_feedback","payload":{"encounter_id":"123"}}"#;
        let sig = sign_webhook(secret, "msg_1", 1791839557, body);
        assert!(sig.starts_with("v1,"));
        assert!(verify_webhook(secret, "msg_1", 1791839557, body, &sig));
        assert!(!verify_webhook(secret, "msg_2", 1791839557, body, &sig));
        assert!(!verify_webhook(secret, "msg_1", 1791839557, b"{}", &sig));
    }
}
