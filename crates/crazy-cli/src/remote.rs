//! Client for a device's management HTTP API.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use crazy_core::api::{PairRequest, Status, UpdateResponse};
use crazy_core::boot::Slot;

/// A device reachable over HTTP.
pub(crate) struct Device {
    base: String,
    auth: String,
    agent: ureq::Agent,
    upload_agent: ureq::Agent,
}

fn agent(timeout: Option<Duration>) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(timeout)
        .http_status_as_error(false)
        .build()
        .new_agent()
}

impl Device {
    pub(crate) fn new(address: &str, token: &str) -> Self {
        Self {
            base: format!("http://{address}"),
            auth: format!("Bearer {token}"),
            agent: agent(Some(Duration::from_secs(10))),
            upload_agent: agent(None),
        }
    }

    fn check(
        path: &str,
        mut resp: ureq::http::Response<ureq::Body>,
    ) -> Result<ureq::http::Response<ureq::Body>> {
        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        let body = resp.body_mut().read_to_string().unwrap_or_default();
        bail!("{path}: HTTP {status}: {}", body.trim());
    }

    fn get(&self, path: &str) -> Result<ureq::http::Response<ureq::Body>> {
        let resp = self
            .agent
            .get(format!("{}{path}", self.base))
            .header("Authorization", &self.auth)
            .call()
            .with_context(|| format!("GET {}{path}", self.base))?;
        Self::check(path, resp)
    }

    /// Sends a POST without a body and returns the response text.
    pub(crate) fn post(&self, path: &str) -> Result<String> {
        let resp = self
            .agent
            .post(format!("{}{path}", self.base))
            .header("Authorization", &self.auth)
            .send_empty()
            .with_context(|| format!("POST {}{path}", self.base))?;
        Ok(Self::check(path, resp)?.body_mut().read_to_string()?)
    }

    /// Sends a pairing code with the hash of a new token. The token itself is not sent.
    pub(crate) fn pair(&self, code: &str, token_sha256: &str) -> Result<()> {
        let resp = self
            .agent
            .post(format!("{}/api/pair", self.base))
            .send_json(PairRequest {
                code: code.to_owned(),
                token_sha256: token_sha256.to_owned(),
            })
            .with_context(|| format!("POST {}/api/pair", self.base))?;
        Self::check("/api/pair", resp)?;
        Ok(())
    }

    pub(crate) fn status(&self) -> Result<Status> {
        Ok(self.get("/api/status")?.body_mut().read_json()?)
    }

    pub(crate) fn logs(&self, service: Option<&str>) -> Result<String> {
        let path = service.map_or_else(
            || "/api/logs".to_owned(),
            |s| format!("/api/services/{s}/logs"),
        );
        Ok(self.get(&path)?.body_mut().read_to_string()?)
    }

    /// Uploads a slot archive into the inactive slot.
    pub(crate) fn upload(&self, archive: &Path, sha256: &str) -> Result<Slot> {
        let file =
            std::fs::File::open(archive).with_context(|| format!("open {}", archive.display()))?;
        let len = file.metadata()?.len();
        let resp = self
            .upload_agent
            .put(format!("{}/api/update", self.base))
            .header("Authorization", &self.auth)
            .header(crazy_core::HEADER_SHA256, sha256)
            .header("Content-Length", len.to_string())
            .send(ureq::SendBody::from_owned_reader(std::io::BufReader::new(
                file,
            )))
            .context("upload update")?;
        let reply: UpdateResponse = Self::check("/api/update", resp)?.body_mut().read_json()?;
        Ok(reply.slot)
    }

    /// Activates the uploaded slot for the next boot.
    pub(crate) fn activate(&self) -> Result<()> {
        self.post("/api/update/activate").map(|_| ())
    }
}
