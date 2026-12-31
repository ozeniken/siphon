//! Downloading a segment, and finding the sound of one that Twitch muted.
//!
//! Every media download goes through [`get`]: live, rewinding, recording and VODs.
//! After a broadcast Twitch takes the sound out of the chunks with music it may not
//! play. A playlist names those `N-muted` or `N-unmuted`, whichever it is, and the
//! silent one is always there as `N-muted`. The one with the sound is not listed,
//! but can often still be had (`notes/vods.md`, "Muted chunks").

use std::pin::pin;
use std::time::Duration;

use futures_util::StreamExt as _;
use siphon_shared::riffle::AUDIO_ONLY;
use tracing::debug;
use tracing::warn;

use crate::disk::fetch_map;
use crate::http::Client;
use crate::http::Error;
use crate::http::Response;
use crate::http::timeout;
use crate::media::dub;
use crate::media::dub::Source;
use crate::playlist::InitMap;
use crate::vods::CHUNK_TIMEOUT;
use crate::vods::MAX_CHUNK;

const SILENT: &str = "-muted.";
/// The two ways a playlist marks a muted chunk.
const MARKS: [&str; 2] = [SILENT, "-unmuted."];
/// What the same chunk with its sound is called.
const WITH_SOUND: [&str; 2] = ["-unmuted.", "."];
/// The other qualities to take the sound from, the least to download first, but
/// 160p after 360p because its sound is poorer.
const SOUND_FROM: [&str; 5] = [AUDIO_ONLY, "360p30", "160p30", "480p30", "720p60"];
const ASKED_AT_ONCE: usize = 4;
/// How long one place may take to answer: playing waits for it.
const PATIENCE: Duration = Duration::from_secs(3);

/// A segment that is being downloaded.
pub enum Segment {
    /// The answer, whatever its status is.
    Arriving(Box<Response>),
    /// It had to be put together.
    Whole(Vec<u8>),
}

/// Asks for a segment, a muted one with its sound if that is still anywhere.
/// `map` is its init segment, if it has one.
pub async fn get(client: &Client, url: &str, map: Option<&InitMap>) -> Result<Segment, Error> {
    let places = places(url);
    if places.is_empty() {
        return arriving(client, url).await;
    }
    // Rare, and large: nobody else should carry its state.
    Box::pin(get_muted(client, url, map, places)).await
}

async fn arriving(client: &Client, url: &str) -> Result<Segment, Error> {
    let response = client.get(url).await?;
    Ok(Segment::Arriving(Box::new(response)))
}

async fn get_muted(
    client: &Client,
    url: &str,
    map: Option<&InitMap>,
    places: Vec<Place>,
) -> Result<Segment, Error> {
    let Some(place) = first_there(client, places).await else {
        return arriving(client, &silent(url)).await;
    };
    debug!(url = place.url, "unmute: the sound is still there");
    if !place.elsewhere {
        let response = client.get(&place.url).await?;
        if response.status.is_success() {
            return Ok(Segment::Arriving(Box::new(response)));
        }
        return arriving(client, &silent(url)).await;
    }

    let sound = timeout(CHUNK_TIMEOUT, Box::pin(sound_of(client, &place, url, map)));
    let muted = async {
        let mut response = client.get(&silent(url)).await?;
        if !response.status.is_success() {
            return Ok(Err(response));
        }
        response.body.read_to_end(MAX_CHUNK).await.map(Ok)
    };
    let (sound, muted) = futures_util::future::join(sound, muted).await;
    let muted = match muted? {
        Ok(muted) => muted,
        Err(refused) => return Ok(Segment::Arriving(Box::new(refused))),
    };
    let Ok(Some(sound)) = sound else {
        return Ok(Segment::Whole(muted));
    };
    let dubbed = dub::dub(
        Source {
            segment: &muted,
            init: sound.muted_init.as_deref(),
        },
        Source {
            segment: &sound.segment,
            init: sound.init.as_deref(),
        },
    );
    Ok(Segment::Whole(dubbed.unwrap_or_else(|error| {
        warn!(url, %error, "unmute: cannot use the sound");
        muted
    })))
}

/// Whether [`get`] would find the sound of a segment. `old` is for a broadcast that
/// no edge has in its cache any more: only one name can answer then, and it does so
/// in every quality or in none.
pub async fn has_sound(client: &Client, url: &str, old: bool) -> bool {
    let mut places = places(url);
    if places.is_empty() {
        return true;
    }
    if old {
        places.truncate(1);
    }
    first_there(client, places).await.is_some()
}

/// The address at which Twitch gives a segment to everybody.
pub fn silent(url: &str) -> String {
    url.replace(MARKS[1], SILENT)
}

/// Where a muted chunk can be with its sound.
struct Place {
    url: String,
    /// The folder of that quality.
    folder: String,
    /// It is not the quality that was asked for.
    elsewhere: bool,
}

/// The first place that has the chunk.
async fn first_there(client: &Client, places: Vec<Place>) -> Option<Place> {
    let found = futures_util::stream::iter(places)
        .map(async |place| {
            let answer = timeout(PATIENCE, client.head(&place.url)).await;
            matches!(answer, Ok(Ok(answer)) if answer.status.is_success()).then_some(place)
        })
        .buffered(ASKED_AT_ONCE)
        .filter_map(std::future::ready);
    pin!(found).next().await
}

/// The address of the folder that a file is in, with the slash.
fn folder_of(url: &str) -> &str {
    let end = url.rfind('/').map_or(0, |slash| slash + 1);
    &url[..end]
}

/// Where the sound of `url` can be, best first. Nowhere when it is not muted.
fn places(url: &str) -> Vec<Place> {
    let own = folder_of(url);
    let name = &url[own.len()..];
    let Some(mark) = MARKS.into_iter().find(|mark| name.contains(mark)) else {
        return Vec::new();
    };
    let all = folder_of(own.trim_end_matches('/'));
    let others = SOUND_FROM.map(|quality| format!("{all}{quality}/"));
    std::iter::once((own.to_owned(), false))
        .chain(others.into_iter().map(|folder| (folder, true)))
        .filter(|(folder, elsewhere)| !elsewhere || folder != own)
        .flat_map(|(folder, elsewhere)| {
            WITH_SOUND.map(|with| Place {
                url: format!("{folder}{}", name.replace(mark, with)),
                folder: folder.clone(),
                elsewhere,
            })
        })
        .collect()
}

/// A chunk of another quality, with what fMP4 needs to read both.
struct Sound {
    segment: Vec<u8>,
    init: Option<Vec<u8>>,
    muted_init: Option<Vec<u8>>,
}

async fn sound_of(
    client: &Client,
    place: &Place,
    url: &str,
    map: Option<&InitMap>,
) -> Option<Sound> {
    let segment = async {
        let mut response = client.get(&place.url).await.ok()?;
        if !response.status.is_success() {
            return None;
        }
        response.body.read_to_end(MAX_CHUNK).await.ok()
    };
    let inits = async {
        let Some(map) = map else {
            return Some((None, None));
        };
        // It has the same name in every folder.
        let name = map.uri.strip_prefix(folder_of(url))?;
        let there = InitMap {
            uri: format!("{}{name}", place.folder),
            byterange: map.byterange,
        };
        let (own, there) =
            futures_util::future::join(fetch_map(client, map), fetch_map(client, &there)).await;
        Some((Some(own.ok()?), Some(there.ok()?)))
    };
    let (segment, inits) = futures_util::future::join(segment, inits).await;
    let (muted_init, init) = inits?;
    Some(Sound {
        segment: segment?,
        init,
        muted_init,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sound_is_looked_for_in_every_quality() {
        // A private VOD's playlist has the other name.
        for listed in ["18-muted.ts", "18-unmuted.ts"] {
            let places = places(&format!("https://a/vod/360p30/{listed}"));
            let urls: Vec<&str> = places.iter().map(|place| place.url.as_str()).collect();
            assert_eq!(
                urls,
                [
                    "https://a/vod/360p30/18-unmuted.ts",
                    "https://a/vod/360p30/18.ts",
                    "https://a/vod/audio_only/18-unmuted.ts",
                    "https://a/vod/audio_only/18.ts",
                    "https://a/vod/160p30/18-unmuted.ts",
                    "https://a/vod/160p30/18.ts",
                    "https://a/vod/480p30/18-unmuted.ts",
                    "https://a/vod/480p30/18.ts",
                    "https://a/vod/720p60/18-unmuted.ts",
                    "https://a/vod/720p60/18.ts",
                ]
            );
            assert_eq!(places.iter().filter(|place| place.elsewhere).count(), 8);
        }
        assert!(places("https://a/vod/360p30/18.ts").is_empty());
        assert_eq!(silent("https://a/18-unmuted.ts"), "https://a/18-muted.ts");
        assert_eq!(silent("https://a/18.ts"), "https://a/18.ts");
    }

    /// Serves `files`, and refuses all others as Twitch does.
    #[cfg(not(miri))]
    fn serve(files: Vec<(&'static str, Vec<u8>)>) -> String {
        use std::io::BufRead as _;
        use std::io::Write as _;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("an address");
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.expect("a connection");
                let mut lines = std::io::BufReader::new(&stream).lines();
                // The client asks four places at once and hangs up on the rest when
                // one has the chunk.
                let Some(Ok(request)) = lines.next() else {
                    continue;
                };
                while lines
                    .next()
                    .is_some_and(|line| line.is_ok_and(|line| !line.is_empty()))
                {}
                let mut words = request.split(' ');
                let head = words.next() == Some("HEAD");
                let path = words.next().expect("a path");
                let file = files.iter().find(|(name, _)| *name == path);
                let status = if file.is_some() {
                    "200 OK"
                } else {
                    "403 Forbidden"
                };
                let body = file.map_or(&[][..], |(_, body)| body);
                let length = body.len();
                // The client may have hung up: it asks for more than it needs.
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
                );
                if !head {
                    let _ = stream.write_all(body);
                }
            }
        });
        format!("http://{address}")
    }

    #[cfg(not(miri))]
    #[test]
    fn it_is_known_beforehand_whether_the_sound_is_there() {
        let host = serve(vec![
            ("/best/1-unmuted.ts", Vec::new()),
            ("/audio_only/2.ts", Vec::new()),
        ]);
        let sound = |name: &str, old| {
            let url = format!("{host}/best/{name}");
            crate::testing::run(async { has_sound(&Client::new(), &url, old).await })
        };
        assert!(sound("0.ts", false));
        assert!(sound("1-muted.ts", true));
        assert!(sound("2-muted.ts", false));
        // Not looked for in the caches any more.
        assert!(!sound("2-muted.ts", true));
        assert!(!sound("3-muted.ts", false));
    }

    /// What is downloaded for the muted chunk 7 of the quality `best`.
    #[cfg(not(miri))]
    fn downloaded(files: Vec<(&'static str, Vec<u8>)>) -> Vec<u8> {
        let host = serve(files);
        crate::testing::run(async {
            let url = format!("{host}/best/7-muted.ts");
            match get(&Client::new(), &url, None).await.expect("an answer") {
                Segment::Whole(bytes) => bytes,
                Segment::Arriving(mut response) => {
                    assert!(response.status.is_success());
                    response.body.read_to_end(MAX_CHUNK).await.expect("a body")
                }
            }
        })
    }

    #[cfg(not(miri))]
    #[test]
    fn a_muted_chunk_comes_with_its_sound_when_there_is_one() {
        use crate::media::dub::tests::segment;

        let muted = || ("/best/7-muted.ts", segment(0, 0, 3));
        let sound = || segment(7, 0, 3);
        // Of its own quality, of another one, and none.
        let own = ("/best/7.ts", b"as it was".to_vec());
        let other = ("/audio_only/7.ts", sound());
        assert_eq!(downloaded(vec![muted(), own, other]), b"as it was");
        let other = ("/360p30/7-unmuted.ts", sound());
        assert_eq!(downloaded(vec![muted(), other]), sound());
        assert_eq!(downloaded(vec![muted()]), muted().1);
        // It is there, but cannot be used.
        let other = ("/audio_only/7.ts", segment(7, 0, 4));
        assert_eq!(downloaded(vec![muted(), other]), muted().1);
    }
}
