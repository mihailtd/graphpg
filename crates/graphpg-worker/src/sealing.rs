//! Payloads and results encrypted in the database (`worker.encryption`).
//!
//! A sealed value is `{"$sealed": "<base64>"}`: a random nonce of 24 bytes and the JSON of the
//! value, encrypted with XSalsa20-Poly1305. That is `crypto_secretbox_easy` of libsodium, so that
//! an application can seal a payload before the database sees it.

use crate::config::{EncryptionConfig, WorkerConfig};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use crypto_secretbox::aead::Aead;
use crypto_secretbox::{KeyInit, Nonce, XSalsa20Poly1305};
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

const FIELD: &str = "$sealed";
const NONCE: usize = 24;
const INTERVAL: Duration = Duration::from_secs(60);

#[derive(Clone, Default)]
pub struct Sealer {
    /// The first seals; all of them open.
    keys: Arc<[XSalsa20Poly1305]>,
    seals: bool,
}

/// Reads a key: 32 bytes in base64.
fn key(text: &str) -> Result<XSalsa20Poly1305, String> {
    let bytes = STANDARD.decode(text.trim()).unwrap_or_default();
    XSalsa20Poly1305::new_from_slice(&bytes)
        .map_err(|_| "must be 32 bytes in base64, such as from `openssl rand -base64 32`".into())
}

fn sealed(value: &Value) -> Option<&str> {
    let fields = value.as_object().filter(|fields| fields.len() == 1)?;
    fields.get(FIELD)?.as_str()
}

pub fn is_sealed(value: &Value) -> bool {
    sealed(value).is_some()
}

/// What the board shows of a value: not the encrypted text, which is of no use to anyone.
pub fn shown(value: Value) -> Value {
    if is_sealed(&value) {
        json!("(encrypted)")
    } else {
        value
    }
}

impl Sealer {
    /// Of a configuration that was validated.
    pub fn of(config: &WorkerConfig) -> Self {
        Self::new(config.worker.encryption.as_ref()).expect("validated encryption keys")
    }

    pub fn new(config: Option<&EncryptionConfig>) -> Result<Self, String> {
        let Some(config) = config else {
            return Ok(Self::default());
        };
        if config.keys.is_empty() {
            return Err("worker.encryption.keys needs a key".into());
        }
        let keys: Result<Vec<_>, _> = config
            .keys
            .iter()
            .enumerate()
            .map(|(n, text)| key(text).map_err(|e| format!("worker.encryption.keys[{n}] {e}")))
            .collect();
        Ok(Self {
            keys: keys?.into(),
            seals: config.seal,
        })
    }

    /// Whether new values are encrypted.
    pub fn seals(&self) -> bool {
        self.seals
    }

    /// The value as it goes to the database.
    pub fn seal(&self, value: &Value) -> Value {
        let key = self.keys.first().filter(|_| self.seals);
        let Some(key) = key.filter(|_| !is_sealed(value)) else {
            return value.clone();
        };
        let mut nonce = [0; NONCE];
        getrandom::fill(&mut nonce).expect("the system has random numbers");
        let text = key
            .encrypt(&Nonce::from(nonce), value.to_string().as_bytes())
            .expect("a value in memory is short enough to encrypt");
        json!({ FIELD: STANDARD.encode([nonce.as_slice(), &text].concat()) })
    }

    /// The value as it was before it was sealed; others stay as they are.
    pub fn open(&self, value: Value) -> Result<Value, &'static str> {
        let Some(text) = sealed(&value) else {
            return Ok(value);
        };
        let bytes = STANDARD.decode(text).unwrap_or_default();
        let (nonce, text) = bytes
            .split_first_chunk::<NONCE>()
            .ok_or("the encrypted value is damaged")?;
        let nonce = Nonce::from(*nonce);
        self.keys
            .iter()
            .find_map(|key| key.decrypt(&nonce, text).ok())
            .and_then(|json| serde_json::from_slice(&json).ok())
            .ok_or("no key of worker.encryption opens the encrypted value")
    }
}

/// Seals the payload of a job that was added in SQL, unless the job has changed since.
pub async fn seal_job(
    pool: &PgPool,
    sealer: &Sealer,
    job_id: &str,
    payload: &Value,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE apalis.jobs
         SET job = convert_to(jsonb_set(convert_from(job, 'UTF8')::jsonb, '{payload}', $2)::text, 'UTF8')
         WHERE id = $1 AND convert_from(job, 'UTF8')::jsonb -> 'payload' = $3",
    )
    .bind(job_id)
    .bind(sealer.seal(payload))
    .bind(payload)
    .execute(pool)
    .await?;
    Ok(())
}

/// Seals the payloads of jobs that wait and were added in SQL, which has no key. Jobs that start
/// sooner are sealed then.
async fn seal_waiting(
    pool: &PgPool,
    sealer: &Sealer,
    queues: &[String],
) -> Result<(), sqlx::Error> {
    let mut last = String::new();
    loop {
        let jobs = sqlx::query(
            "SELECT id, job FROM apalis.jobs
             WHERE status = 'Pending' AND job_type = ANY ($1) AND id > $2
               AND position(convert_to('\"$sealed\"', 'UTF8') IN job) = 0
             ORDER BY id LIMIT 500",
        )
        .bind(queues)
        .bind(&last)
        .fetch_all(pool)
        .await?;
        for job in &jobs {
            let id: String = job.get("id");
            let envelope = serde_json::from_slice::<Value>(job.get::<&[u8], _>("job"));
            if let Some(payload) = envelope.ok().as_ref().and_then(|e| e.get("payload")) {
                seal_job(pool, sealer, &id, payload).await?;
            }
            last = id;
        }
        if jobs.len() < 500 {
            return Ok(());
        }
    }
}

/// Keeps sealing what waits, until shutdown.
pub async fn run(
    pool: PgPool,
    sealer: Sealer,
    queues: Vec<String>,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        if let Err(err) = seal_waiting(&pool, &sealer, &queues).await {
            tracing::warn!(error = %err, "the payloads of waiting jobs could not be encrypted");
        }
        tokio::select! {
            _ = tokio::time::sleep(INTERVAL) => {}
            _ = shutdown.wait_for(|v| *v) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sealer(keys: &[[u8; 32]], seal: bool) -> Sealer {
        let keys = keys.iter().map(|key| STANDARD.encode(key)).collect();
        Sealer::new(Some(&EncryptionConfig { keys, seal })).unwrap()
    }

    #[test]
    fn seals_and_opens() {
        let sealer = sealer(&[[1; 32]], true);
        for value in [json!({"name": "Ann"}), json!([1, "ü"]), json!(null)] {
            let stored = sealer.seal(&value);
            assert!(is_sealed(&stored) && !stored.to_string().contains("Ann"));
            // Never twice, and never the same
            assert_eq!(sealer.seal(&stored), stored);
            assert_ne!(sealer.seal(&value), stored);
            assert_eq!(sealer.open(stored).unwrap(), value);
        }
        assert_eq!(sealer.open(json!({"a": 1})).unwrap(), json!({"a": 1}));
    }

    #[test]
    fn keys_can_be_replaced() {
        let (old, new) = ([1; 32], [2; 32]);
        let stored = sealer(&[old], true).seal(&json!("x"));
        assert_eq!(sealer(&[new, old], true).open(stored.clone()).unwrap(), "x");
        assert!(sealer(&[new], true).open(stored.clone()).is_err());
        assert!(Sealer::default().open(stored.clone()).is_err());
        // To turn it off
        let off = sealer(&[old], false);
        assert_eq!(off.seal(&json!("y")), "y");
        assert_eq!(off.open(stored).unwrap(), "x");
    }

    #[test]
    fn refuses_what_was_changed() {
        let sealer = sealer(&[[1; 32]], true);
        let stored = sealer.seal(&json!("x"));
        let mut bytes = STANDARD.decode(sealed(&stored).unwrap()).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        assert!(sealer
            .open(json!({ FIELD: STANDARD.encode(bytes) }))
            .is_err());
        assert!(sealer.open(json!({ FIELD: "short" })).is_err());
    }

    /// Made with `crypto_secretbox_easy` of libsodium, with the nonce 0, 1, 2, ….
    #[test]
    fn opens_what_libsodium_sealed() {
        let stored = json!({ FIELD: "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXMPCSKCZ2XQQ3pArzQyPf0uE8nDzuBz2sgbJ5KwXkPA==" });
        assert_eq!(
            sealer(&[[7; 32]], true).open(stored).unwrap(),
            json!({"user_id": 42})
        );
    }

    #[test]
    fn keys_are_checked() {
        for keys in [vec![], vec!["c2hvcnQ=".to_string()], vec!["?".to_string()]] {
            assert!(Sealer::new(Some(&EncryptionConfig { keys, seal: true })).is_err());
        }
    }
}
