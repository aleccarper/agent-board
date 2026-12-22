//! Minimal path-style S3 client (compatible with RustFS, MinIO, and AWS S3) using AWS SigV4.
//!
//! Configured via environment variables:
//! - `AGENT_BOARD_S3_ENDPOINT` (e.g. `http://rustfs.apps.svc.cluster.local:9000`)
//! - `AGENT_BOARD_S3_BUCKET` (e.g. `agent-board`)
//! - `AGENT_BOARD_S3_ACCESS_KEY` (or `AWS_ACCESS_KEY_ID`)
//! - `AGENT_BOARD_S3_SECRET_KEY` (or `AWS_SECRET_ACCESS_KEY`)
//! - `AGENT_BOARD_S3_REGION` (optional, default `us-east-1`)
//! - `AGENT_BOARD_S3_PREFIX` (optional, default `files`)

use anyhow::{Context, Result, anyhow, bail};
use ring::{digest, hmac};
use std::io::Read;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub struct S3 {
    endpoint: String,
    host: String,
    bucket: String,
    region: String,
    prefix: String,
    access_key: String,
    secret_key: String,
    agent: ureq::Agent,
}

impl S3 {
    /// Returns `Ok(None)` when `AGENT_BOARD_S3_ENDPOINT` is unset.
    /// Returns an error if S3 is partially configured.
    pub fn from_env() -> Result<Option<S3>> {
        let Some(endpoint) = env_non_empty("AGENT_BOARD_S3_ENDPOINT") else {
            return Ok(None);
        };
        let bucket = env_non_empty("AGENT_BOARD_S3_BUCKET")
            .context("AGENT_BOARD_S3_ENDPOINT is set but AGENT_BOARD_S3_BUCKET is missing")?;
        let access_key = env_non_empty("AGENT_BOARD_S3_ACCESS_KEY")
            .or_else(|| env_non_empty("AWS_ACCESS_KEY_ID"))
            .context("S3 access key missing: set AGENT_BOARD_S3_ACCESS_KEY or AWS_ACCESS_KEY_ID")?;
        let secret_key = env_non_empty("AGENT_BOARD_S3_SECRET_KEY")
            .or_else(|| env_non_empty("AWS_SECRET_ACCESS_KEY"))
            .context("S3 secret key missing: set AGENT_BOARD_S3_SECRET_KEY or AWS_SECRET_ACCESS_KEY")?;
        let region = env_non_empty("AGENT_BOARD_S3_REGION")
            .or_else(|| env_non_empty("AWS_REGION"))
            .unwrap_or_else(|| "us-east-1".to_string());
        let prefix = env_non_empty("AGENT_BOARD_S3_PREFIX").unwrap_or_else(|| "files".to_string());
        Ok(Some(S3::new(&endpoint, &bucket, &region, &prefix, &access_key, &secret_key)?))
    }

    pub fn new(
        endpoint: &str,
        bucket: &str,
        region: &str,
        prefix: &str,
        access_key: &str,
        secret_key: &str,
    ) -> Result<S3> {
        let endpoint = endpoint.trim_end_matches('/').to_string();
        let host = extract_host(&endpoint)?;
        let bucket = bucket.trim_matches('/').to_string();
        if bucket.is_empty() {
            bail!("S3 bucket must not be empty");
        }
        let prefix = prefix.trim_matches('/').to_string();
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .build();
        Ok(S3 {
            endpoint,
            host,
            bucket,
            region: region.to_string(),
            prefix,
            access_key: access_key.to_string(),
            secret_key: secret_key.to_string(),
            agent,
        })
    }

    pub fn key_for(&self, file_id: i64) -> String {
        if self.prefix.is_empty() {
            file_id.to_string()
        } else {
            format!("{}/{file_id}", self.prefix)
        }
    }

    pub fn put(&self, key: &str, content_type: &str, bytes: &[u8]) -> Result<()> {
        let (canonical_uri, url) = self.object_url(key);
        let payload_hash = sha256_hex(bytes);
        let (amz_date, date_stamp) = amz_timestamps();
        let auth = self.authorization(
            "PUT",
            &canonical_uri,
            &payload_hash,
            &amz_date,
            &date_stamp,
            Some(content_type),
        );
        let req = self
            .agent
            .put(&url)
            .set("Host", &self.host)
            .set("Content-Type", content_type)
            .set("x-amz-date", &amz_date)
            .set("x-amz-content-sha256", &payload_hash)
            .set("Authorization", &auth);
        match req.send_bytes(bytes) {
            Ok(_) => Ok(()),
            Err(ureq::Error::Status(code, resp)) => {
                let text = resp.into_string().unwrap_or_default();
                bail!("S3 PUT {key} failed with HTTP {code}: {}", text.trim())
            }
            Err(e) => Err(anyhow!("S3 PUT {key} failed: {e}")),
        }
    }

    pub fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let (canonical_uri, url) = self.object_url(key);
        let payload_hash = sha256_hex(b"");
        let (amz_date, date_stamp) = amz_timestamps();
        let auth = self.authorization("GET", &canonical_uri, &payload_hash, &amz_date, &date_stamp, None);
        let req = self
            .agent
            .get(&url)
            .set("Host", &self.host)
            .set("x-amz-date", &amz_date)
            .set("x-amz-content-sha256", &payload_hash)
            .set("Authorization", &auth);
        match req.call() {
            Ok(resp) => {
                let mut bytes = Vec::new();
                resp.into_reader()
                    .take(crate::files::MAX_FILE_BYTES + 1)
                    .read_to_end(&mut bytes)
                    .with_context(|| format!("reading S3 object {key}"))?;
                if bytes.len() as u64 > crate::files::MAX_FILE_BYTES {
                    bail!("S3 object {key} exceeds size limit");
                }
                Ok(Some(bytes))
            }
            Err(ureq::Error::Status(404, _)) => Ok(None),
            Err(ureq::Error::Status(code, resp)) => {
                let text = resp.into_string().unwrap_or_default();
                bail!("S3 GET {key} failed with HTTP {code}: {}", text.trim())
            }
            Err(e) => Err(anyhow!("S3 GET {key} failed: {e}")),
        }
    }

    pub fn delete(&self, key: &str) -> Result<()> {
        let (canonical_uri, url) = self.object_url(key);
        let payload_hash = sha256_hex(b"");
        let (amz_date, date_stamp) = amz_timestamps();
        let auth = self.authorization("DELETE", &canonical_uri, &payload_hash, &amz_date, &date_stamp, None);
        let req = self
            .agent
            .delete(&url)
            .set("Host", &self.host)
            .set("x-amz-date", &amz_date)
            .set("x-amz-content-sha256", &payload_hash)
            .set("Authorization", &auth);
        match req.call() {
            Ok(_) | Err(ureq::Error::Status(404, _)) => Ok(()),
            Err(ureq::Error::Status(code, resp)) => {
                let text = resp.into_string().unwrap_or_default();
                bail!("S3 DELETE {key} failed with HTTP {code}: {}", text.trim())
            }
            Err(e) => Err(anyhow!("S3 DELETE {key} failed: {e}")),
        }
    }

    fn object_url(&self, key: &str) -> (String, String) {
        let key = key.trim_start_matches('/');
        let encoded_bucket = uri_encode_segment(&self.bucket);
        let encoded_key = key
            .split('/')
            .map(uri_encode_segment)
            .collect::<Vec<_>>()
            .join("/");
        let canonical_uri = format!("/{encoded_bucket}/{encoded_key}");
        let url = format!("{}{canonical_uri}", self.endpoint);
        (canonical_uri, url)
    }

    fn authorization(
        &self,
        method: &str,
        canonical_uri: &str,
        payload_hash: &str,
        amz_date: &str,
        date_stamp: &str,
        content_type: Option<&str>,
    ) -> String {
        let (canonical_headers, signed_headers) = match content_type {
            Some(ct) => (
                format!(
                    "content-type:{ct}\nhost:{}\nx-amz-content-sha256:{payload_hash}\nx-amz-date:{amz_date}\n",
                    self.host
                ),
                "content-type;host;x-amz-content-sha256;x-amz-date",
            ),
            None => (
                format!(
                    "host:{}\nx-amz-content-sha256:{payload_hash}\nx-amz-date:{amz_date}\n",
                    self.host
                ),
                "host;x-amz-content-sha256;x-amz-date",
            ),
        };
        let canonical_request =
            format!("{method}\n{canonical_uri}\n\n{canonical_headers}\n{signed_headers}\n{payload_hash}");
        let scope = format!("{date_stamp}/{}/s3/aws4_request", self.region);
        let string_to_sign = format!(
            "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
            sha256_hex(canonical_request.as_bytes())
        );
        let k_date = hmac_sha256(format!("AWS4{}", self.secret_key).as_bytes(), date_stamp.as_bytes());
        let k_region = hmac_sha256(&k_date, self.region.as_bytes());
        let k_service = hmac_sha256(&k_region, b"s3");
        let k_signing = hmac_sha256(&k_service, b"aws4_request");
        let signature = hex_lower(&hmac_sha256(&k_signing, string_to_sign.as_bytes()));
        format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
            self.access_key
        )
    }
}

fn env_non_empty(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn extract_host(endpoint: &str) -> Result<String> {
    let rest = endpoint
        .strip_prefix("http://")
        .or_else(|| endpoint.strip_prefix("https://"))
        .with_context(|| format!("AGENT_BOARD_S3_ENDPOINT must start with http:// or https://: {endpoint}"))?;
    let host = rest.split('/').next().unwrap_or("");
    if host.is_empty() {
        bail!("invalid S3 endpoint: {endpoint}");
    }
    Ok(host.to_string())
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex_lower(digest::digest(&digest::SHA256, bytes).as_ref())
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    let k = hmac::Key::new(hmac::HMAC_SHA256, key);
    hmac::sign(&k, data).as_ref().to_vec()
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0xf) as usize] as char);
    }
    out
}

fn uri_encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Returns `(YYYYMMDDTHHMMSSZ, YYYYMMDD)` in UTC from the system clock.
fn amz_timestamps() -> (String, String) {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let hour = sod / 3600;
    let minute = (sod % 3600) / 60;
    let second = sod % 60;
    let (year, month, day) = civil_from_days(days);
    let date_stamp = format!("{year:04}{month:02}{day:02}");
    let amz_date = format!("{date_stamp}T{hour:02}{minute:02}{second:02}Z");
    (amz_date, date_stamp)
}

/// Howard Hinnant's `civil_from_days` algorithm (UTC epoch days -> Y-M-D).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (y + if m <= 2 { 1 } else { 0 }, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use tiny_http::{Method, Response, Server};

    #[test]
    fn sigv4_put_get_delete_roundtrip() {
        let server = Server::http(("127.0.0.1", 0)).unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let endpoint = format!("http://{addr}");
        let blobs: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::new(Mutex::new(HashMap::new()));
        let seen_auth: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let blobs_srv = Arc::clone(&blobs);
        let auth_srv = Arc::clone(&seen_auth);

        let handle = std::thread::spawn(move || {
            for _ in 0..4 {
                let mut req = server.recv().unwrap();
                let auth = req
                    .headers()
                    .iter()
                    .find(|h| h.field.equiv("Authorization"))
                    .map(|h| h.value.as_str().to_string())
                    .unwrap_or_default();
                auth_srv.lock().unwrap().push(auth);
                let url = req.url().to_string();
                match req.method() {
                    Method::Put => {
                        let mut data = Vec::new();
                        req.as_reader().read_to_end(&mut data).unwrap();
                        blobs_srv.lock().unwrap().insert(url, data);
                        let _ = req.respond(Response::from_string("").with_status_code(200));
                    }
                    Method::Get => {
                        let found = blobs_srv.lock().unwrap().get(&url).cloned();
                        match found {
                            Some(data) => {
                                let _ = req.respond(Response::from_data(data).with_status_code(200));
                            }
                            None => {
                                let _ = req.respond(Response::from_string("NoSuchKey").with_status_code(404));
                            }
                        }
                    }
                    Method::Delete => {
                        blobs_srv.lock().unwrap().remove(&url);
                        let _ = req.respond(Response::from_string("").with_status_code(204));
                    }
                    _ => {
                        let _ = req.respond(Response::from_string("").with_status_code(405));
                    }
                }
            }
        });

        let s3 = S3::new(&endpoint, "agent-board", "us-east-1", "files", "ak", "sk").unwrap();
        let key = s3.key_for(42);
        assert_eq!(key, "files/42");
        s3.put(&key, "image/png", b"\x89PNG\r\n\x1a\ntest").unwrap();
        assert_eq!(s3.get(&key).unwrap().as_deref(), Some(&b"\x89PNG\r\n\x1a\ntest"[..]));
        s3.delete(&key).unwrap();
        assert_eq!(s3.get(&key).unwrap(), None);

        handle.join().unwrap();
        for auth in seen_auth.lock().unwrap().iter() {
            assert!(auth.starts_with("AWS4-HMAC-SHA256 Credential=ak/"), "{auth}");
            assert!(auth.contains("/us-east-1/s3/aws4_request"), "{auth}");
            assert!(auth.contains("Signature="), "{auth}");
        }
    }

    #[test]
    fn civil_date_matches_known_epochs() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20_808), (2026, 12, 21));
    }
}
