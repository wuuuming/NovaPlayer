//! The NetEase Cloud Music plugin (docs/plugins.md): QR sign-in, the account's own playlists,
//! playlist import from links, quality-selectable stream addresses, online metadata.
//!
//! Flow and endpoints follow NeteaseCloudMusicApi (npm 4.32.0); the weapi encryption follows
//! its util/crypto.js (`crypto.rs`).

mod api;
mod crypto;
mod lyrics;
mod metadata;
mod quality;

use kit::json::Value;
use kit::pipe::{self};

/// A playlist id from a `playlist` url: `ncmlist:123`, bare digits, or a music.163.com link
/// carrying `id=`.
fn playlist_id(url: &str) -> Option<u64> {
    let url = url.trim();
    for p in ["ncmlist:", "ncm:playlist:"] {
        if let Some(rest) = url.strip_prefix(p) {
            return rest.parse().ok();
        }
    }
    if url.bytes().all(|b| b.is_ascii_digit()) {
        return url.parse().ok();
    }
    if kit::util::has_web_host(url, &["music.163.com"]) {
        return kit::util::query_param(url, "id")?.parse().ok();
    }
    None
}

/// A song's URI (`ncm:song:123`), `song_id`'s inverse.
fn song_uri(id: impl std::fmt::Display) -> String {
    format!("ncm:song:{id}")
}

/// A song id from its URI (`ncm:song:123`).
fn song_id(reference: &str) -> Option<u64> {
    let r = reference.trim();
    r.strip_prefix("ncm:song:").unwrap_or(r).parse().ok()
}

/// Clean canonical share URL for a NetEase song (no extra query parameters).
fn share_url(id: u64) -> String {
    format!("https://music.163.com/song?id={id}")
}

/// Extract a NetEase song id from `ncm:song:<id>`, supported web URLs, or share text.
fn song_link_id(input: &str) -> Option<u64> {
    let trimmed = input.trim();
    if let Some(rest) = trimmed.strip_prefix("ncm:song:") {
        return (!rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())).then(|| rest.parse().ok()).flatten();
    }
    for url in kit::util::extract_urls(trimmed) {
        if !kit::util::has_web_host(url, &["music.163.com", "y.music.163.com"]) {
            continue;
        }
        let Some(rest) = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://")) else {
            continue;
        };
        let after_host = rest.find('/').map(|i| &rest[i..]).unwrap_or("");
        let route = after_host.strip_prefix("/#/").or_else(|| after_host.strip_prefix('/')).unwrap_or("");
        let path = route.split(['?', '#']).next().unwrap_or("").trim_end_matches('/');
        if !matches!(path, "song" | "m/song") {
            continue;
        }
        if let Some(id) = kit::util::query_param(url, "id").and_then(|v| v.parse::<u64>().ok()) {
            return Some(id);
        }
    }
    None
}

fn parse_song_uris(req: &Value) -> Result<Vec<u64>, String> {
    let Some(items) = req.get("uris").and_then(Value::as_array) else {
        return Err(kit::pipe::tr("未指定歌曲", "No songs specified").into());
    };
    if items.is_empty() {
        return Err(kit::pipe::tr("未指定歌曲", "No songs specified").into());
    }
    let mut ids = Vec::with_capacity(items.len());
    for item in items {
        let Some(id) = item.as_str().and_then(song_id) else {
            return Err(kit::pipe::tr("无法识别的歌曲", "Unknown song").into());
        };
        ids.push(id);
    }
    Ok(ids)
}

fn main() {
    let client = api::Client::new();
    let connect = std::sync::Mutex::new(kit::connect::ConnectSlot::<()>::default());
    pipe::run_concurrent("NetEase Cloud Music", move |req| {
        client.begin_call(pipe::str_param(req, "call").unwrap_or(""));
        let credential = pipe::str_param(req, "credential").map(str::to_owned);
        match pipe::str_param(req, "call").unwrap_or("") {
            "connect.begin" => {
                let key = client.qr_unikey()?;
                let qr = format!("https://music.163.com/login?codekey={key}");
                connect.lock().unwrap_or_else(|e| e.into_inner()).begin(key.clone(), ());
                pipe::ok(vec![
                    ("session".into(), Value::str(key)),
                    ("show".into(), kit::json::obj(vec![("qr", Value::str(qr))])),
                    ("poll_ms".into(), Value::Num(2000.0)),
                    ("expires_s".into(), Value::Num(300.0)),
                ])
            }
            "connect.poll" => {
                let key = pipe::str_param(req, "session").map(str::to_owned);
                if connect.lock().unwrap_or_else(|e| e.into_inner()).get(key.as_deref()).is_none() {
                    return pipe::fail(kit::pipe::tr("没有进行中的登录", "No sign-in in progress"));
                }
                let key = key.unwrap_or_default();
                let status = client.qr_check(&key)?;
                match status.code {
                    800 => {
                        connect.lock().unwrap_or_else(|e| e.into_inner()).clear();
                        pipe::ok(vec![("state".into(), Value::str("expired"))])
                    }
                    801 | 802 => pipe::ok(vec![("state".into(), Value::str("waiting"))]),
                    803 => {
                        connect.lock().unwrap_or_else(|e| e.into_inner()).clear();
                        // The account's cookies are the credential (the host keeps them in its
                        // vault and hands them back to this plugin only).
                        let pairs: Vec<(&str, &str)> =
                            status.cookies.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
                        let credential = kit::http::cookie_header(&pairs);
                        if !status.cookies.iter().any(|(k, v)| k == "MUSIC_U" && !v.is_empty()) {
                            return pipe::fail(kit::pipe::tr(
                                "登录没有返回凭据",
                                "The sign-in returned no credentials",
                            ));
                        }
                        let name = client
                            .account(&credential)
                            .map(|(_, n)| n)
                            .unwrap_or_else(|_| kit::pipe::tr("网易云用户", "NetEase user").into());
                        pipe::ok(vec![
                            ("state".into(), Value::str("done")),
                            ("credential".into(), Value::str(credential)),
                            ("display_name".into(), Value::str(name)),
                        ])
                    }
                    _ => {
                        connect.lock().unwrap_or_else(|e| e.into_inner()).clear();
                        pipe::ok(vec![
                            ("state".into(), Value::str("failed")),
                            (
                                "error".into(),
                                Value::str(status.message.unwrap_or_else(|| {
                                    format!(
                                        "{} ({})",
                                        kit::pipe::tr("登录状态异常", "Unexpected sign-in state"),
                                        status.code
                                    )
                                })),
                            ),
                        ])
                    }
                }
            }
            "connect.cancel" => {
                connect.lock().unwrap_or_else(|e| e.into_inner()).cancel(pipe::str_param(req, "session"));
                pipe::ok(vec![])
            }
            "connect.end" => {
                connect.lock().unwrap_or_else(|e| e.into_inner()).clear();
                if let Some(c) = credential {
                    client.logout(&c);
                }
                pipe::ok(vec![])
            }
            "lists" => {
                let Some(t) = credential else { return pipe::fail(kit::pipe::tr("未登录", "Not signed in")) };
                let lists = client.user_playlists(&t)?;
                pipe::ok(vec![(
                    "lists".into(),
                    Value::Arr(lists.into_iter().map(kit::responses::UserList::into_json).collect()),
                )])
            }
            "playlist" => {
                let url = pipe::str_param(req, "url").unwrap_or("");
                let Some(id) = playlist_id(url) else {
                    return pipe::fail(kit::pipe::tr("无法识别的网易云歌单链接", "Not a NetEase playlist link"));
                };
                let (name, songs) = client.playlist(id, credential.as_deref())?;
                // A song song/detail never named has nothing to show or play: left out, counted.
                let unavailable = songs.iter().filter(|g| g.title.is_empty()).count();
                let uris: Vec<String> = songs.iter().map(|g| song_uri(g.id)).collect();
                let entries =
                    songs.iter().zip(&uris).filter(|(g, _)| !g.title.is_empty()).map(|(g, u)| kit::m3u8::Entry {
                        uri: u,
                        title: &g.title,
                        artist: &g.artist,
                        album: &g.album,
                        duration: g.duration,
                    });
                pipe::ok(vec![
                    ("m3u8".into(), Value::str(kit::m3u8::write(&name, entries))),
                    ("unavailable".into(), Value::Num(unavailable as f64)),
                ])
            }
            "share" => {
                let uri = pipe::str_param(req, "uri").unwrap_or("");
                let Some(id) = song_id(uri) else {
                    return pipe::fail(kit::pipe::tr("无法识别的歌曲", "Unknown song"));
                };
                pipe::ok(vec![("url".into(), Value::str(share_url(id)))])
            }
            "song" => {
                let url = pipe::str_param(req, "url").unwrap_or("");
                let Some(id) = song_link_id(url) else {
                    return pipe::fail(kit::pipe::tr("无法识别的网易云歌曲链接", "Not a NetEase song link"));
                };
                let song = client.song(id, credential.as_deref())?;
                let mut out =
                    vec![("uri".into(), Value::str(song_uri(song.id))), ("title".into(), Value::str(song.title))];
                if !song.artist.is_empty() {
                    out.push(("artist".into(), Value::str(song.artist)));
                }
                if !song.album.is_empty() {
                    out.push(("album".into(), Value::str(song.album)));
                }
                if let Some(d) = song.duration {
                    out.push(("duration".into(), Value::Num(d)));
                }
                pipe::ok(out)
            }
            "playlist.add" | "playlist.remove" => {
                let Some(t) = credential else { return pipe::fail(kit::pipe::tr("未登录", "Not signed in")) };
                let url = pipe::str_param(req, "url").unwrap_or("");
                let Some(pid) = playlist_id(url) else {
                    return pipe::fail(kit::pipe::tr("无法识别的网易云歌单链接", "Not a NetEase playlist link"));
                };
                let ids = parse_song_uris(req)?;
                let add = pipe::str_param(req, "call") == Some("playlist.add");
                client.edit_playlist(pid, &ids, add, &t)?;
                pipe::ok(vec![])
            }
            "resolve" => {
                let uri = pipe::str_param(req, "uri").unwrap_or("");
                let Some(id) = song_id(uri) else {
                    return pipe::fail(kit::pipe::tr("无法识别的歌曲", "Unknown song"));
                };
                let cap = pipe::str_param(req, "option").unwrap_or("");
                let (url, level) = client.stream_url(id, cap, credential.as_deref())?;
                let name = quality::level_name(&level);
                let mut out = vec![("url".into(), Value::str(url)), ("option".into(), Value::str(level.clone()))];
                if !name.is_empty() {
                    out.push(("option_name".into(), Value::str(name)));
                }
                pipe::ok(out)
            }
            "options" => {
                let uri = pipe::str_param(req, "uri").unwrap_or("");
                let Some(id) = song_id(uri) else {
                    return pipe::fail(kit::pipe::tr("无法识别的歌曲", "Unknown song"));
                };
                let list = client.qualities(id, credential.as_deref())?;
                pipe::ok(vec![(
                    "values".into(),
                    Value::Arr(list.into_iter().map(kit::responses::Quality::into_json).collect()),
                )])
            }
            "thumbs" => {
                let uris: Vec<&str> =
                    req.get("uris").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
                let ids: Vec<u64> = uris.iter().filter_map(|u| song_id(u)).collect();
                let got = client.thumbs(&ids, credential.as_deref())?;
                let tags = got
                    .songs
                    .into_iter()
                    .map(|g| {
                        (
                            song_uri(g.id),
                            kit::responses::TrackTags {
                                title: g.title,
                                artist: g.artist,
                                album: g.album,
                                duration: g.duration,
                            }
                            .into_json(),
                        )
                    })
                    .collect();
                pipe::ok(vec![
                    (
                        "thumbs".into(),
                        Value::Obj(got.urls.into_iter().map(|(id, u)| (song_uri(id), Value::str(u))).collect()),
                    ),
                    ("tags".into(), Value::Obj(tags)),
                ])
            }
            "metadata" => {
                let Some(id) = song_id(pipe::str_param(req, "uri").unwrap_or("")) else {
                    return pipe::ok(vec![]);
                };
                pipe::ok(client.metadata(id, credential.as_deref())?)
            }
            "play_event" => pipe::ok(vec![]),
            other => pipe::fail(format!("unknown call: {other}")),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn share_url_has_only_id_param() {
        let u = share_url(186016);
        assert_eq!(u, "https://music.163.com/song?id=186016");
        let (_, query) = u.split_once('?').unwrap();
        assert_eq!(query, "id=186016");
        assert!(!query.contains('&'));
    }

    #[test]
    fn song_link_id_parses_variants_and_share_text() {
        assert_eq!(song_link_id("ncm:song:123"), Some(123));
        assert_eq!(song_link_id("https://music.163.com/song?id=123"), Some(123));
        assert_eq!(song_link_id("https://music.163.com/song?id=123&userid=999"), Some(123));
        assert_eq!(song_link_id("https://music.163.com/#/song?id=456&uct2=abc"), Some(456));
        assert_eq!(song_link_id("https://y.music.163.com/m/song?id=789&dlt=0846"), Some(789));
        assert_eq!(
            song_link_id("分享周杰伦的单曲《晴天》https://music.163.com/song?id=186016&userid=12345 (@网易云音乐)"),
            Some(186016)
        );
        assert_eq!(song_link_id("（https://y.music.163.com/m/song?id=321）。"), Some(321));
        assert_eq!(song_link_id("https://music.163.com/playlist?id=123"), None);
        assert_eq!(song_link_id("https://music.163.com/#/playlist?id=123"), None);
        assert_eq!(song_link_id("https://evil.test/music.163.com/song?id=123"), None);
        assert_eq!(song_link_id("https://evil.test/?next=https://music.163.com/song?id=123"), None);
        assert_eq!(song_link_id("not a song link"), None);
    }

    #[test]
    fn parse_song_uris_validates_entries() {
        let req = kit::json::parse(r#"{"uris":["ncm:song:10","ncm:song:20"]}"#).unwrap();
        assert_eq!(parse_song_uris(&req).unwrap(), vec![10, 20]);

        let empty = kit::json::parse(r#"{"uris":[]}"#).unwrap();
        assert!(parse_song_uris(&empty).is_err());

        let bad = kit::json::parse(r#"{"uris":["qq:001:002"]}"#).unwrap();
        assert!(parse_song_uris(&bad).is_err());
    }
}
