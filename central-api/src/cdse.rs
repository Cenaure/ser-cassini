//! Minimal client for the Copernicus Data Space Ecosystem (Sentinel Hub APIs).

use anyhow::{bail, Context, Result};
use reqwest::{blocking::Client, StatusCode};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{thread, time::Duration};

const TOKEN_URL: &str =
    "https://identity.dataspace.copernicus.eu/auth/realms/CDSE/protocol/openid-connect/token";
const PROCESS_URL: &str = "https://sh.dataspace.copernicus.eu/api/v1/process";
const CATALOG_URL: &str = "https://sh.dataspace.copernicus.eu/api/v1/catalog/1.0.0/search";

pub struct Cdse {
    http: Client,
    token: String,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
}

impl Cdse {
    /// Authenticate with OAuth client credentials.
    pub fn login(client_id: &str, client_secret: &str) -> Result<Self> {
        let http = Client::builder().timeout(Duration::from_secs(300)).build()?;
        let resp = http
            .post(TOKEN_URL)
            .form(&[
                ("grant_type", "client_credentials"),
                ("client_id", client_id),
                ("client_secret", client_secret),
            ])
            .send()
            .context("token request failed")?;
        if !resp.status().is_success() {
            bail!("CDSE login failed: {} {}", resp.status(), resp.text()?);
        }
        let token = resp.json::<TokenResponse>()?.access_token;
        Ok(Self { http, token })
    }

    /// Run a Process API request and return the raw image bytes.
    /// Retries on 429 (rate limit), honouring Retry-After when present.
    pub fn process(&self, request: &Value, accept: &str) -> Result<Vec<u8>> {
        const ATTEMPTS: u32 = 8;
        for attempt in 1..=ATTEMPTS {
            let resp = self
                .http
                .post(PROCESS_URL)
                .bearer_auth(&self.token)
                .header("Accept", accept)
                .json(request)
                .send()
                .context("process request failed")?;
            let status = resp.status();
            if status == StatusCode::TOO_MANY_REQUESTS && attempt < ATTEMPTS {
                let wait = resp
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.parse::<f64>().ok())
                    // Sentinel Hub sends Retry-After in milliseconds.
                    .map(|ms| Duration::from_millis(ms as u64))
                    .unwrap_or(Duration::from_secs(10 * attempt as u64))
                    .max(Duration::from_secs(5));
                eprintln!("    rate limited, retrying in {}s", wait.as_secs());
                thread::sleep(wait);
                continue;
            }
            if !status.is_success() {
                bail!("Process API error: {} {}", status, resp.text()?);
            }
            return Ok(resp.bytes()?.to_vec());
        }
        unreachable!()
    }

    /// Acquisition datetimes of scenes in a collection over the bbox, newest first.
    pub fn scene_dates(
        &self,
        collection: &str,
        bbox: [f64; 4],
        from: &str,
        to: &str,
    ) -> Result<Vec<String>> {
        let body = json!({
            "collections": [collection],
            "bbox": bbox,
            "datetime": format!("{from}/{to}"),
            "limit": 50,
            "fields": { "include": ["properties.datetime"], "exclude": ["assets", "links"] }
        });
        let resp = self
            .http
            .post(CATALOG_URL)
            .bearer_auth(&self.token)
            .json(&body)
            .send()
            .context("catalog request failed")?;
        if !resp.status().is_success() {
            bail!("Catalog API error: {} {}", resp.status(), resp.text()?);
        }
        let v: Value = resp.json()?;
        let mut dates: Vec<String> = v["features"]
            .as_array()
            .map(|fs| {
                fs.iter()
                    .filter_map(|f| f["properties"]["datetime"].as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        dates.sort_unstable_by(|a, b| b.cmp(a));
        Ok(dates)
    }
}
