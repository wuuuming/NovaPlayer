//! The QQ Music plugin (docs/plugins.md): QR sign-in, the account's own playlists, playlist
//! import from links, highest-quality stream addresses, online metadata.
//!
//! Flow and endpoints follow L-1124/QQMusicApi (modules/login.py, user.py, songlist.py,
//! song.py, lyric.py); the flow reference product is folia-major.

mod api;
mod credential;
mod crypto;
mod login;
mod metadata;
mod session;

use api::{Client, SongRef};
use kit::json::{self, Value};
use kit::pipe::{self};
use std::sync::Mutex;

/// (disstid, dirid) from a `playlist` url: `qqmusic:fav`, `qqmusic:list:<diss>:<dirid>`,
/// `qqmusic:playlist:<diss>`, or a y.qq.com / i.y.qq.com link.
fn playlist_ref(url: &str) -> Option<(u64, u64)> {
    let url = url.trim();
    if url == "qqmusic:fav" {
        return Some((0, 201));
    }
    if let Some(rest) = url.strip_prefix("qqmusic:") {
        if let Some(list) = rest.strip_prefix("list:") {
            let (a, b) = list.split_once(':')?;
            return Some((a.parse().ok()?, b.parse().ok()?));
        }
        let rest = rest.strip_prefix("playlist:").unwrap_or(rest);
        return Some((rest.parse().ok()?, 0));
    }
    if kit::util::has_web_host(url, &["y.qq.com", "i.y.qq.com"]) {
        // https://y.qq.com/n/ryqq/playlist/<id>, ...taoge.html?id=<id>, ?disstid=<id>
        if let Some(seg) = url.split("/playlist/").nth(1) {
            let digits: String = seg.chars().take_while(|c| c.is_ascii_digit()).collect();
            if !digits.is_empty() {
                return Some((digits.parse().ok()?, 0));
            }
        }
        for key in ["disstid", "id"] {
            if let Some(value) = kit::util::query_param(url, key) {
                return Some((value.parse().ok()?, 0));
            }
        }
    }
    None
}

/// (mid, media_mid) from a song's URI `qq:<mid>:<media_mid>`.
fn stream_ref(r: &str) -> Option<(String, String)> {
    let rest = r.strip_prefix("qq:")?;
    let (mid, media) = rest.split_once(':').unwrap_or((rest, ""));
    let valid = |s: &str| s.len() <= 128 && s.bytes().all(|b| b.is_ascii_alphanumeric());
    (!mid.is_empty() && valid(mid) && valid(media)).then(|| (mid.to_string(), media.to_string()))
}

/// Clean canonical share URL for a QQ Music song.
fn share_url(mid: &str) -> String {
    format!("https://y.qq.com/n/ryqq/songDetail/{mid}")
}

/// Extract a QQ Music song identifier from `qq:<mid>:<media_mid>`, web URLs, or share text.
fn song_link_ref(input: &str) -> Option<SongRef> {
    let valid_mid = |s: &str| !s.is_empty() && s.len() <= 128 && s.bytes().all(|b| b.is_ascii_alphanumeric());
    let trimmed = input.trim();
    if let Some((mid, _)) = stream_ref(trimmed) {
        return Some(SongRef::Mid(mid));
    }
    for url in kit::util::extract_urls(trimmed) {
        if !kit::util::has_web_host(url, &["y.qq.com", "i.y.qq.com"]) {
            continue;
        }
        let Some(rest) = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://")) else {
            continue;
        };
        let after_host = rest.find('/').map(|i| &rest[i..]).unwrap_or("");
        let path = after_host.split(['?', '#']).next().unwrap_or("");
        if let Some(seg) = path.strip_prefix("/n/ryqq/songDetail/") {
            let mid = seg.split('/').next().unwrap_or("");
            if valid_mid(mid) {
                return Some(SongRef::Mid(mid.to_string()));
            }
        }
        if let Some(seg) = path.strip_prefix("/n/yqq/song/") {
            if let Some(mid) = seg.split('/').next().and_then(|s| s.strip_suffix(".html")) {
                if valid_mid(mid) {
                    return Some(SongRef::Mid(mid.to_string()));
                }
            }
        }
        if path == "/v8/playsong.html" || path.ends_with("/playsong.html") {
            if let Some(mid) = kit::util::query_param(url, "songmid").filter(|m| valid_mid(m)) {
                return Some(SongRef::Mid(mid.to_string()));
            }
            if let Some(id) =
                kit::util::query_param(url, "songid").and_then(|v| v.parse::<u64>().ok()).filter(|&n| n > 0)
            {
                return Some(SongRef::Id(id));
            }
        }
    }
    None
}

fn parse_song_mids(req: &Value) -> Result<Vec<String>, String> {
    let Some(items) = req.get("uris").and_then(Value::as_array) else {
        return Err(kit::pipe::tr("未指定歌曲", "No songs specified").into());
    };
    if items.is_empty() {
        return Err(kit::pipe::tr("未指定歌曲", "No songs specified").into());
    }
    let mut mids = Vec::with_capacity(items.len());
    for item in items {
        let Some((mid, _)) = item.as_str().and_then(stream_ref) else {
            return Err(kit::pipe::tr("无法识别的歌曲", "Unknown song").into());
        };
        mids.push(mid);
    }
    Ok(mids)
}

fn with_updated(mut fields: Vec<(String, Value)>, updated: Option<String>) -> pipe::Answer {
    if let Some(u) = updated {
        fields.push(("updated_credential".into(), Value::str(u)));
    }
    pipe::ok(fields)
}

fn main() {
    let client = Client::new();
    let connect = Mutex::new(kit::connect::ConnectSlot::<login::QrSession>::default());
    let credentials = session::Session::default();
    pipe::run_concurrent("QQ Music", move |req| {
        client.http.begin_call(pipe::str_param(req, "call").unwrap_or(""));
        let credential = pipe::str_param(req, "credential");
        match pipe::str_param(req, "call").unwrap_or("") {
            "connect.begin" => {
                let (sess, text) = login::create(&client)?;
                let id = format!("qq-{}", kit::util::rand_hex(8));
                connect.lock().unwrap_or_else(|e| e.into_inner()).begin(id.clone(), sess);
                pipe::ok(vec![
                    ("session".into(), Value::str(id)),
                    ("show".into(), json::obj(vec![("qr", Value::str(text))])),
                    ("poll_ms".into(), Value::Num(2000.0)),
                    ("expires_s".into(), Value::Num(300.0)),
                ])
            }
            "connect.poll" => {
                let sess =
                    connect.lock().unwrap_or_else(|e| e.into_inner()).get(pipe::str_param(req, "session")).cloned();
                let Some(sess) = sess else {
                    return pipe::fail(kit::pipe::tr("没有进行中的登录", "No sign-in in progress"));
                };
                match login::check(&client, &sess)? {
                    login::Poll::Waiting => pipe::ok(vec![("state".into(), Value::str("waiting"))]),
                    login::Poll::Expired => {
                        connect.lock().unwrap_or_else(|e| e.into_inner()).clear();
                        pipe::ok(vec![("state".into(), Value::str("expired"))])
                    }
                    login::Poll::Failed(e) => {
                        connect.lock().unwrap_or_else(|e| e.into_inner()).clear();
                        pipe::ok(vec![("state".into(), Value::str("failed")), ("error".into(), Value::str(e))])
                    }
                    login::Poll::Done(c) => {
                        connect.lock().unwrap_or_else(|e| e.into_inner()).clear();
                        credentials.clear();
                        let name = client.nickname(&c).unwrap_or_else(|| c.uin_str());
                        let credential = json::write(&c.to_json());
                        pipe::ok(vec![
                            ("state".into(), Value::str("done")),
                            ("credential".into(), Value::str(credential)),
                            ("display_name".into(), Value::str(name)),
                        ])
                    }
                }
            }
            "connect.cancel" => {
                connect.lock().unwrap_or_else(|e| e.into_inner()).cancel(pipe::str_param(req, "session"));
                pipe::ok(vec![])
            }
            "connect.end" => {
                if let Ok(Some(r)) = credentials.credential(&client, credential) {
                    client.logout(&r.credential);
                }
                credentials.clear();
                client.clear_sip();
                connect.lock().unwrap_or_else(|e| e.into_inner()).clear();
                pipe::ok(vec![])
            }
            "lists" => {
                let r = credentials.credential(&client, credential)?.ok_or(kit::pipe::tr("未登录", "Not signed in"))?;
                let lists = client.user_lists(&r.credential)?;
                with_updated(
                    vec![(
                        "lists".into(),
                        Value::Arr(lists.into_iter().map(kit::responses::UserList::into_json).collect()),
                    )],
                    r.updated,
                )
            }
            "playlist" => {
                let url = pipe::str_param(req, "url").unwrap_or("");
                let Some((diss, dirid)) = playlist_ref(url) else {
                    return pipe::fail(kit::pipe::tr("无法识别的 QQ 音乐歌单链接", "Not a QQ Music playlist link"));
                };
                let r = credentials.credential(&client, credential)?;
                let (c, updated) = match r {
                    Some(res) => (Some(res.credential), res.updated),
                    None => (None, None),
                };
                let (name, songs) = client.playlist(diss, dirid, c.as_ref())?;
                // Withheld songs (no rights, taken down) have nothing to play: left out, counted.
                let unavailable = songs.iter().filter(|g| !g.playable).count();
                let uris: Vec<String> = songs.iter().map(|g| format!("qq:{}:{}", g.mid, g.media_mid)).collect();
                let entries = songs.iter().zip(&uris).filter(|(g, _)| g.playable).map(|(g, u)| kit::m3u8::Entry {
                    uri: u,
                    title: &g.title,
                    artist: &g.artist,
                    album: &g.album,
                    duration: g.duration,
                });
                with_updated(
                    vec![
                        ("m3u8".into(), Value::str(kit::m3u8::write(&name, entries))),
                        ("unavailable".into(), Value::Num(unavailable as f64)),
                    ],
                    updated,
                )
            }
            "share" => {
                let uri = pipe::str_param(req, "uri").unwrap_or("");
                let Some((mid, _)) = stream_ref(uri) else {
                    return pipe::fail(kit::pipe::tr("无法识别的歌曲", "Unknown song"));
                };
                pipe::ok(vec![("url".into(), Value::str(share_url(&mid)))])
            }
            "song" => {
                let url = pipe::str_param(req, "url").unwrap_or("");
                let Some(song_ref) = song_link_ref(url) else {
                    return pipe::fail(kit::pipe::tr("无法识别的 QQ 音乐歌曲链接", "Not a QQ Music song link"));
                };
                let r = credentials.credential(&client, credential)?;
                let (c, updated) = match r {
                    Some(res) => (Some(res.credential), res.updated),
                    None => (None, None),
                };
                let song = client.track_info(&song_ref, c.as_ref())?;
                let mut out = vec![
                    ("uri".into(), Value::str(format!("qq:{}:{}", song.mid, song.media_mid))),
                    ("title".into(), Value::str(song.title)),
                ];
                if !song.artist.is_empty() {
                    out.push(("artist".into(), Value::str(song.artist)));
                }
                if !song.album.is_empty() {
                    out.push(("album".into(), Value::str(song.album)));
                }
                if let Some(d) = song.duration {
                    out.push(("duration".into(), Value::Num(d)));
                }
                with_updated(out, updated)
            }
            "playlist.add" | "playlist.remove" => {
                let r = credentials.credential(&client, credential)?.ok_or(kit::pipe::tr("未登录", "Not signed in"))?;
                let url = pipe::str_param(req, "url").unwrap_or("");
                let Some((diss, dirid)) = playlist_ref(url) else {
                    return pipe::fail(kit::pipe::tr("无法识别的 QQ 音乐歌单链接", "Not a QQ Music playlist link"));
                };
                let mids = parse_song_mids(req)?;
                let add = pipe::str_param(req, "call") == Some("playlist.add");
                client.edit_playlist(diss, dirid, &mids, add, &r.credential)?;
                with_updated(vec![], r.updated)
            }
            "resolve" => {
                let uri = pipe::str_param(req, "uri").unwrap_or("");
                let Some((mid, media)) = stream_ref(uri) else {
                    return pipe::fail(kit::pipe::tr("无法识别的歌曲", "Unknown song"));
                };
                let r = credentials.credential(&client, credential)?;
                let (c, updated) = match r {
                    Some(res) => (Some(res.credential), res.updated),
                    None => (None, None),
                };
                let url = client.stream_url(&mid, &media, c.as_ref())?;
                with_updated(vec![("url".into(), Value::str(url))], updated)
            }
            "thumbs" => {
                let uris: Vec<String> = req
                    .get("uris")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
                let by_mid: Vec<(String, String)> =
                    uris.iter().filter_map(|u| stream_ref(u).map(|(m, _)| (m, u.clone()))).collect();
                let mids: Vec<String> = by_mid.iter().map(|(m, _)| m.clone()).collect();
                let r = credentials.credential(&client, credential)?;
                let (c, updated) = match r {
                    Some(res) => (Some(res.credential), res.updated),
                    None => (None, None),
                };
                let got = client.thumbs(&mids, c.as_ref())?;
                let urls: std::collections::HashMap<String, String> = got.urls.into_iter().collect();
                let mut got_tags: std::collections::HashMap<String, kit::responses::TrackTags> =
                    got.tags.into_iter().collect();
                with_updated(
                    vec![
                        (
                            "thumbs".into(),
                            Value::Obj(
                                by_mid
                                    .iter()
                                    .filter_map(|(m, u)| urls.get(m).map(|t| (u.clone(), Value::str(t.clone()))))
                                    .collect(),
                            ),
                        ),
                        (
                            "tags".into(),
                            Value::Obj(
                                by_mid
                                    .into_iter()
                                    .filter_map(|(m, u)| got_tags.remove(&m).map(|t| (u, t.into_json())))
                                    .collect(),
                            ),
                        ),
                    ],
                    updated,
                )
            }
            "metadata" => {
                let Some((mid, _)) = stream_ref(pipe::str_param(req, "uri").unwrap_or("")) else {
                    return pipe::ok(vec![]);
                };
                let r = credentials.credential(&client, credential)?;
                let (c, updated) = match r {
                    Some(res) => (Some(res.credential), res.updated),
                    None => (None, None),
                };
                with_updated(client.metadata(&mid, c.as_ref())?, updated)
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
    fn share_url_is_canonical() {
        assert_eq!(share_url("0039MnYb0qxYhV"), "https://y.qq.com/n/ryqq/songDetail/0039MnYb0qxYhV");
    }

    #[test]
    fn song_link_ref_parses_variants_and_share_text() {
        assert_eq!(song_link_ref("qq:0039MnYb0qxYhV:002media"), Some(SongRef::Mid("0039MnYb0qxYhV".into())));
        assert_eq!(
            song_link_ref("https://y.qq.com/n/ryqq/songDetail/0039MnYb0qxYhV"),
            Some(SongRef::Mid("0039MnYb0qxYhV".into()))
        );
        assert_eq!(
            song_link_ref("https://y.qq.com/n/ryqq/songDetail/0039MnYb0qxYhV?ADTAG=abc#frag"),
            Some(SongRef::Mid("0039MnYb0qxYhV".into()))
        );
        assert_eq!(
            song_link_ref("https://y.qq.com/n/yqq/song/0039MnYb0qxYhV.html"),
            Some(SongRef::Mid("0039MnYb0qxYhV".into()))
        );
        assert_eq!(
            song_link_ref("https://i.y.qq.com/v8/playsong.html?songmid=0039MnYb0qxYhV&ADTAG=myqq"),
            Some(SongRef::Mid("0039MnYb0qxYhV".into()))
        );
        assert_eq!(song_link_ref("https://i.y.qq.com/v8/playsong.html?songid=97773&type=0"), Some(SongRef::Id(97773)));
        assert_eq!(
            song_link_ref("「晴天」https://y.qq.com/n/ryqq/songDetail/0039MnYb0qxYhV @QQ音乐"),
            Some(SongRef::Mid("0039MnYb0qxYhV".into()))
        );
        assert_eq!(song_link_ref("https://y.qq.com/n/ryqq/playlist/12345"), None);
        assert_eq!(song_link_ref("https://evil.test/y.qq.com/n/ryqq/songDetail/0039MnYb0qxYhV"), None);
        assert_eq!(song_link_ref("https://evil.test/?next=https://y.qq.com/n/ryqq/songDetail/0039MnYb0qxYhV"), None);
        assert_eq!(song_link_ref("not a link"), None);
    }

    #[test]
    fn parse_song_mids_validates_entries() {
        let req = json::parse(r#"{"uris":["qq:001ABC:002DEF","qq:003GHI:004JKL"]}"#).unwrap();
        assert_eq!(parse_song_mids(&req).unwrap(), vec!["001ABC", "003GHI"]);

        let empty = json::parse(r#"{"uris":[]}"#).unwrap();
        assert!(parse_song_mids(&empty).is_err());

        let bad = json::parse(r#"{"uris":["ncm:song:123"]}"#).unwrap();
        assert!(parse_song_mids(&bad).is_err());
    }
}
