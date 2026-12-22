//! The stdin/stdout loop (docs/plugins.md §The pipe): one request line in, one answer line
//! out; nothing else on stdout (diagnostics go to stderr, the host logs them under the
//! plugin's id).

use crate::json::{self, Value};
use novaplayer_plugin_protocol::MAX_LINE_BYTES;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::io::{self, BufRead, Read, Write};
use std::sync::{Arc, Condvar, Mutex};

thread_local! {
    /// Per-request locale flag (true for Chinese locales), isolated across concurrent workers.
    static ZH: Cell<bool> = const { Cell::new(false) };
}

/// Restores the previous thread-local locale flag when the request scope exits.
struct LocaleGuard(bool);

impl Drop for LocaleGuard {
    fn drop(&mut self) {
        ZH.with(|z| z.set(self.0));
    }
}

/// Whether `locale` selects Chinese text.
pub fn is_zh(locale: Option<&str>) -> bool {
    locale.is_some_and(|l| l.starts_with("zh"))
}

/// Runs `f` with the thread-local locale set for `locale`, restoring the prior value on exit.
pub fn with_locale<R>(locale: Option<&str>, f: impl FnOnce() -> R) -> R {
    let prev = ZH.with(|z| z.replace(is_zh(locale)));
    let _guard = LocaleGuard(prev);
    f()
}

/// The text in the player's language for the request being answered: `zh` for a Chinese
/// locale, else `en` (English when the request names none).
pub fn tr<'a>(zh: &'a str, en: &'a str) -> &'a str {
    tr_for(ZH.with(Cell::get), zh, en)
}

/// Locale-explicit variant of [`tr`] for callers that carry the flag directly.
pub fn tr_for<'a>(zh_locale: bool, zh: &'a str, en: &'a str) -> &'a str {
    if zh_locale {
        zh
    } else {
        en
    }
}

/// What a call handler returns: ok with extra answer fields, or an error message.
pub type Answer = Result<Vec<(String, Value)>, String>;

pub fn ok(fields: Vec<(String, Value)>) -> Answer {
    Ok(fields)
}

pub fn fail(why: impl Into<String>) -> Answer {
    Err(why.into())
}

fn format_answer(id: u64, answer: Answer) -> String {
    let mut m: BTreeMap<String, Value> = BTreeMap::new();
    m.insert("id".into(), Value::Num(id as f64));
    match answer {
        Ok(fields) => {
            m.insert("ok".into(), Value::Bool(true));
            for (k, v) in fields {
                if k != "id" && k != "ok" {
                    m.insert(k, v);
                }
            }
        }
        Err(e) => {
            m.insert("ok".into(), Value::Bool(false));
            m.insert("error".into(), Value::str(e));
        }
    }
    let mut line = json::write(&Value::Obj(m));
    if line.len() > MAX_LINE_BYTES {
        line = json::write(&json::obj(vec![
            ("id", Value::Num(id as f64)),
            ("ok", Value::Bool(false)),
            ("error", Value::str("answer exceeds protocol line limit")),
        ]));
    }
    line.push('\n');
    line
}

fn hello_answer(name: &str) -> Answer {
    ok(vec![("name".into(), Value::str(name)), ("api".into(), Value::Num(novaplayer_plugin_protocol::API.into()))])
}

/// Runs the sequential protocol loop. `hello` is answered here (`name`, `api 3`); everything
/// else goes to `handler`, which gets the whole request object (use `req.get("call")`, ...).
pub fn run(name: &str, mut handler: impl FnMut(&Value) -> Answer) {
    let stdin = std::io::stdin();
    let mut out = std::io::stdout().lock();
    let mut input = stdin.lock();
    let mut buf = Vec::new();
    loop {
        let line = match read_line(&mut input, &mut buf) {
            Ok(Some(line)) => line,
            Ok(None) => break,
            Err(e) => {
                eprintln!("bad request line: {e}");
                break;
            }
        };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let req = match json::parse(line) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("bad request line: {e}");
                continue;
            }
        };
        let Some(id) = req.get("id").and_then(Value::as_u64) else {
            eprintln!("request missing integer id");
            continue;
        };
        let answer = with_locale(str_param(&req, "locale"), || {
            if str_param(&req, "call") == Some("hello") {
                hello_answer(name)
            } else {
                handler(&req)
            }
        });
        let line = format_answer(id, answer);
        if out.write_all(line.as_bytes()).and_then(|_| out.flush()).is_err() {
            break;
        }
    }
}

/// Maximum number of concurrently executing requests for [`run_concurrent`].
const MAX_INFLIGHT: usize = 16;

#[derive(Default)]
struct Inflight {
    count: Mutex<usize>,
    cv: Condvar,
}

impl Inflight {
    fn acquire(&self) {
        let mut c = self.count.lock().unwrap_or_else(|e| e.into_inner());
        while *c >= MAX_INFLIGHT {
            c = self.cv.wait(c).unwrap_or_else(|e| e.into_inner());
        }
        *c += 1;
    }

    fn release(&self) {
        let mut c = self.count.lock().unwrap_or_else(|e| e.into_inner());
        *c = c.saturating_sub(1);
        self.cv.notify_one();
    }
}

struct Permit(Arc<Inflight>);
impl Drop for Permit {
    fn drop(&mut self) {
        self.0.release();
    }
}

/// Runs the concurrent protocol loop for plugins declaring `"concurrent": true`.
/// `hello` replies immediately on the reader loop; other calls execute on worker threads
/// (bounded to `MAX_INFLIGHT`) with isolated per-request locale TLS and serialized stdout writes.
pub fn run_concurrent<F>(name: &str, handler: F)
where
    F: Fn(&Value) -> Answer + Send + Sync + 'static,
{
    let stdin = std::io::stdin();
    let out = Arc::new(Mutex::new(std::io::stdout()));
    let handler = Arc::new(handler);
    let inflight = Arc::new(Inflight::default());
    let mut input = stdin.lock();
    let mut buf = Vec::new();
    loop {
        let line = match read_line(&mut input, &mut buf) {
            Ok(Some(line)) => line,
            Ok(None) => break,
            Err(e) => {
                eprintln!("bad request line: {e}");
                break;
            }
        };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let req = match json::parse(line) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("bad request line: {e}");
                continue;
            }
        };
        let Some(id) = req.get("id").and_then(Value::as_u64) else {
            eprintln!("request missing integer id");
            continue;
        };
        if str_param(&req, "call") == Some("hello") {
            let line = format_answer(id, hello_answer(name));
            let mut w = out.lock().unwrap_or_else(|e| e.into_inner());
            if w.write_all(line.as_bytes()).and_then(|_| w.flush()).is_err() {
                break;
            }
            continue;
        }
        inflight.acquire();
        let permit = Permit(inflight.clone());
        let handler = handler.clone();
        let out = out.clone();
        let spawned = std::thread::Builder::new().spawn(move || {
            let _permit = permit;
            let answer = with_locale(str_param(&req, "locale"), || handler(&req));
            let line = format_answer(id, answer);
            let mut w = out.lock().unwrap_or_else(|e| e.into_inner());
            let _ = w.write_all(line.as_bytes()).and_then(|_| w.flush());
        });
        if let Err(e) = spawned {
            eprintln!("failed to spawn worker: {e}");
        }
    }
    // Wait for in-flight requests to finish writing before process exit.
    let mut c = inflight.count.lock().unwrap_or_else(|e| e.into_inner());
    while *c > 0 {
        c = inflight.cv.wait(c).unwrap_or_else(|e| e.into_inner());
    }
}

/// Bounded even when a peer never sends a newline. Oversized input terminates the pipe.
fn read_line<'a>(input: &mut impl BufRead, bytes: &'a mut Vec<u8>) -> io::Result<Option<&'a str>> {
    bytes.clear();
    input.take((MAX_LINE_BYTES + 2) as u64).read_until(b'\n', bytes)?;
    if bytes.is_empty() {
        return Ok(None);
    }
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
    }
    if bytes.len() > MAX_LINE_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "request exceeds protocol line limit"));
    }
    std::str::from_utf8(bytes).map(Some).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// A call's string parameter.
pub fn str_param<'a>(req: &'a Value, k: &str) -> Option<&'a str> {
    req.get(k).and_then(Value::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locale_is_isolated_across_threads() {
        let zh_thread = std::thread::spawn(|| {
            with_locale(Some("zh-CN"), || {
                std::thread::sleep(std::time::Duration::from_millis(20));
                tr("中文", "English")
            })
        });
        let en_thread = std::thread::spawn(|| {
            with_locale(Some("en-US"), || {
                std::thread::sleep(std::time::Duration::from_millis(10));
                tr("中文", "English")
            })
        });
        assert_eq!(zh_thread.join().unwrap(), "中文");
        assert_eq!(en_thread.join().unwrap(), "English");
        // Restores prior value after exiting scope.
        with_locale(Some("zh-CN"), || {
            assert_eq!(tr("甲", "A"), "甲");
            with_locale(Some("en"), || assert_eq!(tr("甲", "A"), "A"));
            assert_eq!(tr("甲", "A"), "甲");
        });
    }
}
