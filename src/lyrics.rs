//! Song lyrics from LRCLIB (lrclib.net): free, no account, time-synced where it has them.
//! Only the song's title, artist, album and length are sent.

use serde_json::Value;
use std::time::Duration;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Lyrics {
    /// Lines with the time (ms) they start, in order. Empty when only plain lyrics exist.
    pub synced: Vec<(u64, String)>,
    /// The lines without times (used when there are no synced ones).
    pub plain: Vec<String>,
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        // LRCLIB asks apps to name themselves.
        .user_agent("Pluck (https://github.com/MrPeanut3/pluck)")
        .build()
}

/// Lyrics for a song, or None if LRCLIB has none (or only marks it as instrumental).
pub fn fetch(
    title: &str,
    artist: &str,
    album: &str,
    duration_ms: u64,
) -> Result<Option<Lyrics>, String> {
    let agent = agent();
    let secs = (duration_ms / 1000).to_string();
    // The exact match first (it uses the length too), then a search.
    let exact = agent
        .get("https://lrclib.net/api/get")
        .query("track_name", title)
        .query("artist_name", artist)
        .query("album_name", album)
        .query("duration", &secs)
        .call();
    let record = match exact {
        Ok(resp) => resp.into_json::<Value>().ok(),
        Err(ureq::Error::Status(404, _)) => {
            let found = agent
                .get("https://lrclib.net/api/search")
                .query("track_name", title)
                .query("artist_name", artist)
                .call()
                .map_err(|_| "Can't reach the lyrics service.".to_string())?
                .into_json::<Value>()
                .map_err(|_| "The lyrics service sent something odd.".to_string())?;
            found.as_array().and_then(|list| {
                // Prefer a synced one.
                list.iter()
                    .find(|r| r["syncedLyrics"].is_string())
                    .or_else(|| list.iter().find(|r| r["plainLyrics"].is_string()))
                    .cloned()
            })
        }
        Err(_) => return Err("Can't reach the lyrics service.".into()),
    };
    Ok(record.and_then(|r| from_record(&r)))
}

fn from_record(r: &Value) -> Option<Lyrics> {
    let synced = r["syncedLyrics"]
        .as_str()
        .map(parse_lrc)
        .unwrap_or_default();
    let plain: Vec<String> = r["plainLyrics"]
        .as_str()
        .map(|t| t.lines().map(str::to_owned).collect())
        .unwrap_or_default();
    (!synced.is_empty() || plain.iter().any(|l| !l.trim().is_empty()))
        .then_some(Lyrics { synced, plain })
}

/// Reads LRC text: lines like `[01:23.45] words`, a line may carry several times.
pub fn parse_lrc(text: &str) -> Vec<(u64, String)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let mut rest = line.trim();
        let mut times = Vec::new();
        while let Some(stripped) = rest.strip_prefix('[') {
            let Some(end) = stripped.find(']') else { break };
            match parse_time(&stripped[..end]) {
                Some(ms) => times.push(ms),
                None => break, // a tag like [ar:...], not a time
            }
            rest = stripped[end + 1..].trim_start();
        }
        for ms in times {
            out.push((ms, rest.to_string()));
        }
    }
    out.sort_by_key(|(ms, _)| *ms);
    out
}

fn parse_time(t: &str) -> Option<u64> {
    let (m, s) = t.split_once(':')?;
    let m: u64 = m.trim().parse().ok()?;
    let s: f64 = s.trim().parse().ok()?;
    Some(m * 60_000 + (s * 1000.0).round() as u64)
}

/// The line being sung at `pos_ms` (None before the first one starts).
pub fn current_line(synced: &[(u64, String)], pos_ms: u64) -> Option<usize> {
    let n = synced.partition_point(|(ms, _)| *ms <= pos_ms);
    n.checked_sub(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_lrc_lines_tags_and_repeated_times() {
        let lrc = "[ar:Someone]\n[00:01.50] First\n[00:03.00][00:10.25] Chorus\n[00:05.00]\n";
        let lines = parse_lrc(lrc);
        assert_eq!(
            lines,
            vec![
                (1500, "First".to_string()),
                (3000, "Chorus".to_string()),
                (5000, String::new()),
                (10250, "Chorus".to_string()),
            ]
        );
    }

    #[test]
    fn finds_the_line_being_sung() {
        let lines = parse_lrc("[00:01.00] a\n[00:02.00] b\n[00:04.00] c");
        assert_eq!(current_line(&lines, 500), None);
        assert_eq!(current_line(&lines, 1000), Some(0));
        assert_eq!(current_line(&lines, 3999), Some(1));
        assert_eq!(current_line(&lines, 60_000), Some(2));
    }

    #[test]
    fn a_record_without_words_is_no_lyrics() {
        let r: Value =
            serde_json::json!({"instrumental": true, "plainLyrics": null, "syncedLyrics": null});
        assert_eq!(from_record(&r), None);
        let r: Value = serde_json::json!({"plainLyrics": "one\ntwo", "syncedLyrics": null});
        assert_eq!(from_record(&r).unwrap().plain, vec!["one", "two"]);
    }
}
