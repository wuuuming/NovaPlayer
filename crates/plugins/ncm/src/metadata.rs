//! NetEase metadata, lyrics and sized album covers.
use crate::api::Client;
use kit::json::{self, Value};

pub struct Thumbs {
    pub urls: Vec<(u64, String)>,
    pub songs: Vec<crate::api::Song>,
}

impl Client {
    /// Small covers and song tags for many songs (v3/song/detail, up to 500 a request).
    pub fn thumbs(&self, ids: &[u64], token: Option<&str>) -> Result<Thumbs, String> {
        let mut urls = Vec::new();
        let mut songs = Vec::new();
        let mut any_ok = false;
        let mut last_err = None;
        for batch in ids.chunks(500) {
            let c = batch.iter().map(|id| format!("{{\"id\":{id}}}")).collect::<Vec<_>>().join(",");
            let a = match self.call("v3/song/detail", json::obj(vec![("c", Value::str(format!("[{c}]")))]), token) {
                Ok(a) => {
                    any_ok = true;
                    a
                }
                Err(e) => {
                    last_err = Some(e);
                    continue;
                }
            };
            for s in a.body.get("songs").and_then(Value::as_array).into_iter().flatten() {
                if let Some(song) = crate::api::song_of(s) {
                    songs.push(song);
                }
                let (Some(id), Some(u)) =
                    (s.get("id").and_then(Value::as_u64), s.at(&["al", "picUrl"]).and_then(Value::as_str))
                else {
                    continue;
                };
                if !u.is_empty() {
                    urls.push((id, format!("{}?param=120y120", crate::api::https(u).split('?').next().unwrap_or(u))));
                }
            }
        }
        if !ids.is_empty() && !any_ok {
            return Err(last_err.unwrap_or_else(|| "thumbs failed".into()));
        }
        Ok(Thumbs { urls, songs })
    }

    /// Online metadata: the song's words, its cover, its lyrics (v3/song/detail, song/lyric/v1).
    pub fn metadata(&self, id: u64, token: Option<&str>) -> Result<Vec<(String, Value)>, String> {
        let mut out: Vec<(String, Value)> = Vec::new();
        let detail =
            json::obj(vec![("c", Value::str(format!("[{{\"id\":{id}}}]"))), ("ids", Value::str(format!("[{id}]")))]);
        let mut detail_err = None;
        match self.call("v3/song/detail", detail, token) {
            Ok(a) => {
                if let Some(s) = a.body.get("songs").and_then(Value::as_array).and_then(|s| s.first()) {
                    let artist = s
                        .get("ar")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter().filter_map(|x| x.get("name").and_then(Value::as_str)).collect::<Vec<_>>().join("/")
                        })
                        .unwrap_or_default();
                    for (k, v) in [
                        ("title", s.get("name").and_then(Value::as_str).map(str::to_owned)),
                        ("artist", Some(artist).filter(|a| !a.is_empty())),
                        ("album", s.at(&["al", "name"]).and_then(Value::as_str).map(str::to_owned)),
                        ("cover", s.at(&["al", "picUrl"]).and_then(Value::as_str).map(cover_url)),
                        (
                            "date",
                            s.get("publishTime").and_then(Value::as_f64).map(|ms| {
                                let days = (ms / 1000.0 / 86400.0) as i64;
                                util_date(days)
                            }),
                        ),
                    ] {
                        if let Some(v) = v {
                            out.push((k.into(), Value::str(v)));
                        }
                    }
                }
            }
            Err(e) => detail_err = Some(e),
        }
        // Word by word where the song has it (`song/lyric/v1`'s yrc), else the plain LRC.
        out.extend(self.lyrics(id, token));
        if out.is_empty() {
            if let Some(e) = detail_err {
                return Err(e);
            }
        }
        Ok(out)
    }
}

/// The cover at the size a player draws. NetEase's image host serves the album master (often a
/// 3000 × 3000 PNG of 12 MB) unless asked: `param=1024y1024` gives a 1024 px one.
fn cover_url(u: &str) -> String {
    let u = crate::api::https(u);
    if u.contains("param=") {
        return u;
    }
    let sep = if u.contains('?') { '&' } else { '?' };
    format!("{u}{sep}param=1024y1024")
}

/// Days since 1970-01-01 → "YYYY-MM-DD".
fn util_date(days: i64) -> String {
    // Howard Hinnant's civil-from-days.
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

#[cfg(test)]
mod cover_tests {
    #[test]
    fn covers_are_asked_at_1024() {
        assert_eq!(
            super::cover_url("http://p4.music.126.net/a==/1.jpg"),
            "https://p4.music.126.net/a==/1.jpg?param=1024y1024"
        );
        assert_eq!(
            super::cover_url("https://p4.music.126.net/a==/1.jpg?param=300y300"),
            "https://p4.music.126.net/a==/1.jpg?param=300y300"
        );
    }
}
