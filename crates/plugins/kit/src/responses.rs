//! Named protocol response records shared by service adapters.
use crate::json::{self, Value};

pub struct UserList {
    pub url: String,
    pub name: String,
    pub count: Option<u64>,
    pub group: &'static str,
}

impl UserList {
    pub fn into_json(self) -> Value {
        let mut fields =
            vec![("url", Value::str(self.url)), ("name", Value::str(self.name)), ("group", Value::str(self.group))];
        if let Some(count) = self.count {
            fields.push(("count", Value::Num(count as f64)));
        }
        json::obj(fields)
    }
}

pub struct Quality {
    pub id: String,
    pub name: String,
    pub label: String,
}

impl Quality {
    pub fn into_json(self) -> Value {
        json::obj(vec![("id", Value::str(self.id)), ("name", Value::str(self.name)), ("label", Value::str(self.label))])
    }
}

/// Optional per-song metadata returned alongside `thumbs`.
pub struct TrackTags {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration: Option<f64>,
}

impl TrackTags {
    pub fn into_json(self) -> Value {
        let mut fields = Vec::new();
        for (k, v) in [("title", self.title), ("artist", self.artist), ("album", self.album)] {
            if !v.trim().is_empty() {
                fields.push((k, Value::str(v)));
            }
        }
        if let Some(d) = self.duration.filter(|d| *d > 0.0) {
            fields.push(("duration", Value::Num(d)));
        }
        json::obj(fields)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn track_tags_omits_empty_fields() {
        let v = TrackTags { title: "Song".into(), artist: " ".into(), album: "Album".into(), duration: Some(0.0) }
            .into_json();
        assert_eq!(v.get("title").and_then(Value::as_str), Some("Song"));
        assert!(v.get("artist").is_none());
        assert_eq!(v.get("album").and_then(Value::as_str), Some("Album"));
        assert!(v.get("duration").is_none());
    }
}
