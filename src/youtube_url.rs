//! Finds a YouTube video ID in text shared from a phone.

const ID_LEN: usize = 11;

/// Return the ID of the first YouTube video linked in `text`.
///
/// `text` may contain more than the link, because apps often add a title.
pub fn extract_video_id(text: &str) -> Option<&str> {
    text.match_indices("http")
        .find_map(|(start, _)| video_id_from_url(&text[start..]))
}

fn video_id_from_url(text: &str) -> Option<&str> {
    let rest = text
        .strip_prefix("https://")
        .or_else(|| text.strip_prefix("http://"))?;
    let url = rest.split(char::is_whitespace).next()?;
    let (host, path) = url.split_once('/')?;
    match host.to_ascii_lowercase().as_str() {
        "youtu.be" => leading_id(path),
        "youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com" => {
            if let Some(id) = path
                .strip_prefix("shorts/")
                .or_else(|| path.strip_prefix("live/"))
            {
                return leading_id(id);
            }
            let query = path.strip_prefix("watch?")?.split('#').next()?;
            query
                .split('&')
                .find_map(|pair| pair.strip_prefix("v="))
                .and_then(leading_id)
        }
        _ => None,
    }
}

/// The ID at the start of `text`, if it is exactly [`ID_LEN`] characters long.
fn leading_id(text: &str) -> Option<&str> {
    let is_id_char = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    let end = text.find(|c| !is_id_char(c)).unwrap_or(text.len());
    (end == ID_LEN).then(|| &text[..end])
}

#[cfg(test)]
mod tests {
    use super::extract_video_id;

    #[test]
    fn accepts_supported_links() {
        for link in [
            "https://www.youtube.com/watch?v=aqz-KE-bpKQ",
            "http://youtube.com/watch?v=aqz-KE-bpKQ",
            "https://m.youtube.com/watch?app=desktop&v=aqz-KE-bpKQ&t=5s",
            "https://music.youtube.com/watch?v=aqz-KE-bpKQ#x",
            "https://youtu.be/aqz-KE-bpKQ?si=abc",
            "https://www.youtube.com/shorts/aqz-KE-bpKQ",
            "https://www.youtube.com/live/aqz-KE-bpKQ?feature=share",
            "https://YOUTU.BE/aqz-KE-bpKQ",
            "Big Buck Bunny https://youtu.be/aqz-KE-bpKQ via YouTube",
            "Füße: https://example.com/ https://youtu.be/aqz-KE-bpKQ",
        ] {
            assert_eq!(extract_video_id(link), Some("aqz-KE-bpKQ"), "{link}");
        }
    }

    #[test]
    fn rejects_everything_else() {
        for link in [
            "",
            "aqz-KE-bpKQ",
            "https://example.com/watch?v=aqz-KE-bpKQ",
            "https://youtube.com.evil.example/watch?v=aqz-KE-bpKQ",
            "https://youtube.com@evil.example/watch?v=aqz-KE-bpKQ",
            "https://youtu.be/short",
            "https://youtu.be/aqz-KE-bpKQtoolong",
            "https://www.youtube.com/watch?list=PL123",
            "https://www.youtube.com/@channel",
            "file:///etc/passwd",
        ] {
            assert_eq!(extract_video_id(link), None, "{link}");
        }
    }
}
