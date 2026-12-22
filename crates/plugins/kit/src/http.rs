//! Blocking HTTPS for the service APIs: per-call headers and cookies, redirect control, and
//! Set-Cookie capture (the login flows live on cookies). Safe to share across concurrent worker
//! threads: per-call budgets live in thread-local storage and optional pacing uses a mutex.

use crate::json::{self, Value};
use std::cell::Cell;
use std::sync::Mutex;
use std::time::{Duration, Instant};

thread_local! {
    /// Per-request deadline on the executing worker thread.
    static DEADLINE: Cell<Option<Instant>> = const { Cell::new(None) };
}

struct DeadlineGuard(Option<Instant>);

impl Drop for DeadlineGuard {
    fn drop(&mut self) {
        DEADLINE.with(|d| d.set(self.0));
    }
}

pub struct Http {
    follow: ureq::Agent,
    nofollow: ureq::Agent,
    timeout: Duration,
    min_interval: Option<Duration>,
    last_request: Mutex<Option<Instant>>,
}

/// One response: status, body, the Set-Cookie pairs it carried, and its headers.
pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
    pub cookies: Vec<(String, String)>,
    pub headers: Vec<(String, String)>,
}

impl Response {
    pub fn text(&self) -> Result<String, String> {
        String::from_utf8(self.body.clone()).map_err(|_| "response is not UTF-8".to_string())
    }
    pub fn json(&self) -> Result<Value, String> {
        json::parse(&self.text()?)
    }
    /// The value of the first `Set-Cookie: name=...`.
    pub fn cookie(&self, name: &str) -> Option<String> {
        self.cookies.iter().find(|(n, _)| n == name).map(|(_, v)| v.clone())
    }
    pub fn header(&self, name: &str) -> Option<String> {
        self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.clone())
    }
}

fn err(e: ureq::Error) -> String {
    format!("network: {e}")
}

impl Http {
    pub fn new(timeout: Duration) -> Self {
        let agent = |redirects: u32| {
            let config = ureq::Agent::config_builder()
                .timeout_global(Some(timeout))
                .http_status_as_error(false)
                .max_redirects(redirects)
                .build();
            ureq::Agent::new_with_config(config)
        };
        Http { follow: agent(5), nofollow: agent(0), timeout, min_interval: None, last_request: Mutex::new(None) }
    }

    /// Configures a thread-safe minimum interval between outbound HTTP requests.
    pub fn with_min_interval(mut self, interval: Duration) -> Self {
        self.min_interval = (!interval.is_zero()).then_some(interval);
        self
    }

    /// Sets the end-to-end budget for subsequent HTTP calls on the current thread.
    /// Leave time for JSON serialization and pipe writes before the host kills the process.
    pub fn begin_call(&self, call: &str) {
        let deadline = Instant::now() + novaplayer_plugin_protocol::budget(call);
        DEADLINE.with(|d| d.set(Some(deadline)));
    }

    /// Runs `f` with an isolated per-thread budget for `call`, restoring any prior deadline.
    pub fn with_call_budget<R>(&self, call: &str, f: impl FnOnce() -> R) -> R {
        let next = Instant::now() + novaplayer_plugin_protocol::budget(call);
        let prev = DEADLINE.with(|d| d.replace(Some(next)));
        let _guard = DeadlineGuard(prev);
        f()
    }

    pub fn remaining(&self) -> Result<Duration, String> {
        let remaining =
            DEADLINE.with(Cell::get).map(|d| d.saturating_duration_since(Instant::now())).unwrap_or(self.timeout);
        if remaining.is_zero() {
            return Err("request budget exhausted".into());
        }
        Ok(remaining.min(self.timeout))
    }

    fn pace(&self) -> Result<(), String> {
        let Some(interval) = self.min_interval else { return Ok(()) };
        let wait = {
            let mut last = self.last_request.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            let scheduled = match *last {
                Some(prev) => (prev + interval).max(now),
                None => now,
            };
            let wait = scheduled.saturating_duration_since(now);
            if wait > self.remaining()? {
                return Err("request budget exhausted".into());
            }
            *last = Some(scheduled);
            wait
        };
        if !wait.is_zero() {
            std::thread::sleep(wait);
        }
        Ok(())
    }

    /// GET `url`; `redirects`: follow them (default) or return the 3xx itself (login flows
    /// read its cookies and Location).
    pub fn get(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        cookies: &[(&str, &str)],
        redirects: bool,
    ) -> Result<Response, String> {
        self.pace()?;
        let agent = if redirects { &self.follow } else { &self.nofollow };
        let mut req = agent.get(url).config().timeout_global(Some(self.remaining()?)).build();
        for &(k, v) in headers {
            req = req.header(k, v);
        }
        if !cookies.is_empty() {
            req = req.header("Cookie", cookie_header(cookies));
        }
        finish(req.call().map_err(err)?)
    }

    /// POST with an `application/x-www-form-urlencoded` body.
    pub fn post_form(
        &self,
        url: &str,
        form: &str,
        headers: &[(&str, &str)],
        cookies: &[(&str, &str)],
        redirects: bool,
    ) -> Result<Response, String> {
        self.post(url, form.as_bytes(), "application/x-www-form-urlencoded", headers, cookies, redirects)
    }

    /// POST with an `application/json` body.
    pub fn post_json(
        &self,
        url: &str,
        body: &str,
        headers: &[(&str, &str)],
        cookies: &[(&str, &str)],
    ) -> Result<Response, String> {
        self.post(url, body.as_bytes(), "application/json", headers, cookies, false)
    }

    fn post(
        &self,
        url: &str,
        body: &[u8],
        content_type: &str,
        headers: &[(&str, &str)],
        cookies: &[(&str, &str)],
        redirects: bool,
    ) -> Result<Response, String> {
        self.pace()?;
        let agent = if redirects { &self.follow } else { &self.nofollow };
        let mut req =
            agent.post(url).config().timeout_global(Some(self.remaining()?)).build().content_type(content_type);
        for &(k, v) in headers {
            req = req.header(k, v);
        }
        if !cookies.is_empty() {
            req = req.header("Cookie", cookie_header(cookies));
        }
        finish(req.send(body).map_err(err)?)
    }
}

pub fn cookie_header(cookies: &[(&str, &str)]) -> String {
    cookies.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("; ")
}

fn finish(res: ureq::http::Response<ureq::Body>) -> Result<Response, String> {
    let status = res.status().as_u16();
    if status >= 400 {
        return Err(format!("HTTP {status}"));
    }
    let headers = res.headers();
    let mut cookies = Vec::new();
    for v in headers.get_all("set-cookie") {
        let Ok(v) = v.to_str() else { continue };
        // "name=value; Path=/; ..." — the pair before the first ';'.
        let pair = v.split(';').next().unwrap_or("");
        if let Some((n, val)) = pair.split_once('=') {
            cookies.push((n.trim().to_string(), val.trim().to_string()));
        }
    }
    let mut hs = Vec::new();
    for (n, v) in headers.iter() {
        if let Ok(v) = v.to_str() {
            hs.push((n.as_str().to_string(), v.to_string()));
        }
    }
    let mut body = res.into_body();
    let bytes = body.with_config().limit(16 * 1024 * 1024).read_to_vec().map_err(|e| format!("network: {e}"))?;
    Ok(Response { status, body: bytes, cookies, headers: hs })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn http_is_send_and_sync_with_isolated_deadlines_and_pacing() {
        fn assert_sync<T: Send + Sync>() {}
        assert_sync::<Http>();

        let http = Arc::new(Http::new(Duration::from_secs(10)).with_min_interval(Duration::from_millis(25)));
        let h1 = http.clone();
        let t1 = std::thread::spawn(move || h1.with_call_budget("playlist", || h1.remaining().unwrap()));
        let h2 = http.clone();
        let t2 = std::thread::spawn(move || {
            h2.with_call_budget("read", || {
                DEADLINE.with(|d| d.set(Some(Instant::now() + Duration::from_secs(2))));
                h2.remaining().unwrap()
            })
        });
        let r1 = t1.join().unwrap();
        let r2 = t2.join().unwrap();
        assert!(r1 > Duration::from_secs(5), "playlist thread kept its own budget: {r1:?}");
        assert!(r2 <= Duration::from_secs(2), "read thread kept its own budget: {r2:?}");

        let start = Instant::now();
        http.pace().unwrap();
        http.pace().unwrap();
        assert!(start.elapsed() >= Duration::from_millis(20), "pacing enforced");
    }
}
