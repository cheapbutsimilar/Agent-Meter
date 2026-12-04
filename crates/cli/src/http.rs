//! Blocking HTTP client for the usage endpoints, as the app's (honours HTTPS_PROXY and the
//! OS trust store). Only the `refresh` command ever builds one.

use agentmeter_core::usage::{Http, HttpResponse};
use std::time::Duration;

pub struct UreqHttp {
    agent: ureq::Agent,
}

impl UreqHttp {
    pub fn new(timeout: Duration) -> Self {
        let agent = ureq::AgentBuilder::new()
            .timeout(timeout)
            .try_proxy_from_env(true)
            .user_agent("agentmeter/0.1")
            .build();
        Self { agent }
    }
}

impl Http for UreqHttp {
    fn request(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, String)],
        body: Option<String>,
    ) -> Result<HttpResponse, String> {
        let mut req = self.agent.request(method, url);
        for (k, v) in headers {
            req = req.set(k, v);
        }
        let res = match body {
            Some(b) => req.send_string(&b),
            None => req.call(),
        };
        match res {
            Ok(r) => {
                let status = r.status();
                let body = r.into_string().map_err(|e| e.to_string())?;
                Ok(HttpResponse { status, body })
            }
            Err(ureq::Error::Status(status, r)) => Ok(HttpResponse {
                status,
                body: r.into_string().unwrap_or_default(),
            }),
            Err(e) => Err(e.to_string()),
        }
    }
}
