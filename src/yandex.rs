//! Native Yandex Music downloads: signed file info, curl transfer with
//! progress, AES-CTR decryption and an ffmpeg remux with Luna-compatible tags.
//!
//! Volna keeps its no-TLS-stack rule: every network step runs through the
//! system `curl`, while the two small crypto primitives (HMAC-SHA256 signing
//! and AES-CTR decryption) come from pure-Rust crates. Downloads are strictly
//! user-initiated from the F7 catalogue and always request the original
//! lossless stream; a lossy answer is refused instead of silently downgraded.

use crate::catalog::Row;
use crate::online::url_encode;
use aes::cipher::{Block, BlockCipherEncrypt, KeyInit};
use aes::{Aes128, Aes192, Aes256};
use base64::Engine as _;
use hmac::{Hmac, Mac};
use serde_json::Value;
use sha2::Sha256;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Shared signing secret of the Yandex desktop client; the per-track URL it
/// signs is public metadata, same as the Luna Mod it mirrors.
const SECRET_KEY: &[u8] = b"kzqU4XhfCaY6B6JTHODeq5";
/// Client version header; get-file-info answers 403 without a valid version.
const CLIENT_VERSION: &str = "5.127.0";
/// Codecs requested for strict lossless: real FLAC and FLAC-in-MP4.
const CODECS: [&str; 2] = ["flac", "flac-mp4"];
/// Refuse anything beyond this size; 128 MiB covers the longest FLACs.
const MAX_BYTES: u64 = 128 * 1024 * 1024;

/// Bytes received so far for one Yandex download worker, shown in the
/// transfers modal. The final result travels separately as `AppEvent`.
#[derive(Clone, Debug)]
pub struct YandexUpdate {
    pub track: String,
    pub bytes: u64,
}

/// Normalised `get-file-info` payload for one track.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackFile {
    pub codec: String,
    pub key: Option<String>,
    pub urls: Vec<String>,
}

/// Token source: `VOLNA_YANDEX_TOKEN`, else `<config dir>/yandex_token`.
pub fn load_token(config_dir: &Path) -> Result<String, &'static str> {
    if let Ok(value) = std::env::var("VOLNA_YANDEX_TOKEN") {
        return validate_token(&value);
    }
    let path = config_dir.join("yandex_token");
    let value = std::fs::read_to_string(&path).map_err(|_| {
        if cfg!(windows) {
            "No Yandex token. Run volna --extract-yandex-token or set VOLNA_YANDEX_TOKEN"
        } else {
            "No Yandex token. Run extract-yandex-token.sh or set VOLNA_YANDEX_TOKEN"
        }
    })?;
    validate_token(&value)
}

fn validate_token(value: &str) -> Result<String, &'static str> {
    let token = value.trim();
    if token.is_empty()
        || token.len() > 256
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return Err(if cfg!(windows) {
            "Yandex token looks invalid. Run volna --extract-yandex-token again"
        } else {
            "Yandex token looks invalid. Run extract-yandex-token.sh again"
        });
    }
    Ok(token.to_owned())
}

/// HMAC-SHA256 signature the Yandex API expects: base64 without padding, the
/// same shape the desktop client produces (`btoa(...).slice(0, -1)`).
pub fn sign(
    ts: u64,
    track_id: &str,
    quality: &str,
    codecs_joined: &str,
    transport: &str,
) -> String {
    let mut data = String::with_capacity(64);
    data.push_str(&ts.to_string());
    data.push_str(track_id);
    data.push_str(quality);
    data.push_str(codecs_joined);
    data.push_str(transport);
    let mut mac = Hmac::<Sha256>::new_from_slice(SECRET_KEY).expect("HMAC accepts any key length");
    mac.update(data.as_bytes());
    let code = mac.finalize().into_bytes();
    base64::engine::general_purpose::STANDARD_NO_PAD.encode(&code[..])
}

/// Fetches signed download info for one track, retrying transient failures
/// the way Luna does: at most ten attempts, 150 ms apart.
pub fn file_info(token: &str, track_id: &str) -> Result<TrackFile, &'static str> {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let quality = "lossless";
    let sign = sign(ts, track_id, quality, &CODECS.join(""), "encraw");
    let url = format!(
        "https://api.music.yandex.net/get-file-info?ts={ts}&trackId={track_id}&quality={quality}&codecs={}&transports=encraw&sign={}",
        url_encode(&CODECS.join(",")),
        url_encode(&sign)
    );
    let mut last = "Yandex file info unavailable";
    for attempt in 0..10 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(150));
        }
        match request_file_info(token, &url, track_id) {
            Ok(file) => return Ok(file),
            Err(FileError::Retry(message)) => last = message,
            Err(FileError::Fatal(message)) => return Err(message),
        }
    }
    Err(last)
}

#[derive(Debug)]
enum FileError {
    Retry(&'static str),
    Fatal(&'static str),
}

fn request_file_info(token: &str, url: &str, track_id: &str) -> Result<TrackFile, FileError> {
    const LIMIT: u64 = 1024 * 1024;
    // The desktop-client version header is mandatory; without it Yandex
    // answers 403 not-allowed. The token never reaches a shell: curl gets
    // every header as its own argument.
    let args: Vec<String> = vec![
        "-q".into(),
        "--silent".into(),
        "--proto".into(),
        "=https".into(),
        "--connect-timeout".into(),
        "4".into(),
        "--max-time".into(),
        "18".into(),
        "--max-filesize".into(),
        "1048576".into(),
        "--write-out".into(),
        "\n%{http_code}".into(),
        "-H".into(),
        format!("Authorization: OAuth {token}"),
        "-H".into(),
        format!("X-Yandex-Music-Client: YandexMusicDesktopAppWindows/{CLIENT_VERSION}"),
        "-H".into(),
        "X-Yandex-Music-Frontend: new".into(),
        "-H".into(),
        "X-Yandex-Music-Without-Invocation-Info: 1".into(),
        url.to_owned(),
    ];
    let mut child = Command::new("curl")
        .args(&args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|_| FileError::Fatal("Yandex download requires curl"))?;
    let mut body = Vec::new();
    let read = child
        .stdout
        .take()
        .unwrap()
        .take(LIMIT + 5)
        .read_to_end(&mut body);
    let status = child
        .wait()
        .map_err(|_| FileError::Retry("Could not read the file info"))?;
    if read.is_err() || !status.success() {
        return Err(FileError::Retry("Yandex network error or timeout"));
    }
    let split = body
        .iter()
        .rposition(|b| *b == b'\n')
        .ok_or(FileError::Retry("Missing HTTP status"))?;
    match &body[split + 1..] {
        b"200" => parse_file_info(&body[..split], track_id),
        b"401" => Err(FileError::Fatal(
            "Yandex rejected the token (401). Re-extract it from Luna",
        )),
        b"403" => Err(FileError::Retry(
            "Yandex access denied (403); the token may have expired",
        )),
        b"404" => Err(FileError::Fatal("Yandex could not find this track")),
        b"429" => Err(FileError::Retry("Yandex rate limit; try again later")),
        _ => Err(FileError::Retry("Yandex file info request failed")),
    }
}

fn parse_file_info(body: &[u8], track_id: &str) -> Result<TrackFile, FileError> {
    let response: Value =
        serde_json::from_slice(body).map_err(|_| FileError::Retry("Invalid Yandex JSON"))?;
    let raw = response
        .get("result")
        .and_then(|result| result.get("downloadInfo"))
        .or_else(|| response.get("downloadInfo"))
        .ok_or(FileError::Retry("Yandex returned no file info"))?;
    let returned = match raw.get("trackId") {
        Some(Value::Number(number)) => number.as_u64().map(|n| n.to_string()),
        Some(value) => value.as_str().map(str::to_owned),
        None => None,
    };
    if returned.as_deref() != Some(track_id) {
        return Err(FileError::Retry("Track id mismatch in the Yandex response"));
    }
    let codec = raw
        .get("codec")
        .and_then(Value::as_str)
        .map(str::to_lowercase)
        .filter(|codec| !codec.is_empty())
        .ok_or(FileError::Fatal("Yandex did not report an audio codec"))?;
    if !CODECS.contains(&codec.as_str()) {
        return Err(FileError::Fatal(
            "Yandex offers a lossy preview, not the original FLAC",
        ));
    }
    let key = raw
        .get("key")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .filter(|key| !key.is_empty());
    let mut urls: Vec<String> = Vec::new();
    for url in raw.get("url").and_then(Value::as_str).into_iter().chain(
        raw.get("urls")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str),
    ) {
        if !url.is_empty() && !urls.iter().any(|seen: &String| seen == url) {
            urls.push(url.to_owned());
        }
    }
    if urls.is_empty() {
        return Err(FileError::Fatal("Yandex returned no download links"));
    }
    Ok(TrackFile { codec, key, urls })
}

/// Full download of one catalogue row into `destination`, reporting progress
/// on `tx`. Runs on a worker thread; every failure is a user-facing message.
pub fn download(
    row: &Row,
    destination: &Path,
    config_dir: &Path,
    tx: Sender<YandexUpdate>,
) -> Result<String, &'static str> {
    if !crate::catalog::numeric(&row.id) || row.duration_ms == 0 {
        return Err("Missing catalogue ID or duration");
    }
    if !destination.is_dir() {
        return Err("Download folder unavailable");
    }
    let token = load_token(config_dir)?;
    let file = file_info(&token, &row.id)?;
    let track = format!("{} — {}", row.artist, row.title);
    let stem = file_stem(row);
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let work = destination.join(format!(".volna-yandex-{}-{nonce}", std::process::id()));
    let result = (|| {
        std::fs::create_dir_all(&work).map_err(|_| "Cannot create temporary folder")?;
        let encrypted = work.join("audio.part");
        let mut last_error = "No allowed download mirror";
        let mut seen = std::collections::HashSet::new();
        for url in file.urls.iter().filter(|url| seen.insert((*url).clone())) {
            if !allowed_url(url) {
                continue;
            }
            match fetch_mirror(url, &encrypted, &track, &tx) {
                Ok(()) => break,
                Err(message) => last_error = message,
            }
        }
        if !encrypted.is_file() {
            return Err(last_error);
        }
        if let Some(key) = &file.key {
            decrypt_file(&encrypted, key)?;
        }
        let output = work.join(format!("{stem}.flac"));
        remux(&encrypted, &output, row)?;
        crate::catalog::verify_flac(&output, &row.id, row.duration_ms)?;
        publish(&output, destination, row, &stem)
    })();
    let _ = std::fs::remove_dir_all(&work);
    result
}

/// Streams one mirror with curl, polling the temp file for progress and
/// giving up when the transfer stalls for 90 seconds.
fn fetch_mirror(
    url: &str,
    temp: &Path,
    track: &str,
    tx: &Sender<YandexUpdate>,
) -> Result<(), &'static str> {
    let mut child = Command::new("curl")
        .args([
            "-q",
            "--silent",
            "--proto",
            "=https",
            "--max-time",
            "600",
            "--max-filesize",
            "134217728",
            "-o",
        ])
        .arg(temp)
        .args(["-w", "%{http_code}"])
        .arg(url)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|_| "Yandex download requires curl")?;
    let stdout = child.stdout.take();
    let mut last_report = Instant::now() - Duration::from_millis(200);
    let mut last_size = 0;
    let mut last_change = Instant::now();
    let mut status = String::new();
    let exit = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("Could not read the download");
            }
        }
        let size = std::fs::metadata(temp).map(|m| m.len()).unwrap_or(0);
        if size != last_size {
            last_size = size;
            last_change = Instant::now();
            if last_report.elapsed() >= Duration::from_millis(200) {
                last_report = Instant::now();
                let _ = tx.send(YandexUpdate {
                    track: track.to_owned(),
                    bytes: size,
                });
            }
        } else if last_change.elapsed() >= Duration::from_secs(90) {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Download stalled; Yandex stopped sending data");
        }
        std::thread::sleep(Duration::from_millis(250));
    };
    if let Some(mut out) = stdout {
        let _ = out.read_to_string(&mut status);
    }
    let http = status.trim();
    if !exit.success() || http != "200" {
        return Err(match http {
            "403" => "Yandex download denied (403); the token may have expired",
            "404" => "Download link expired (404); search again",
            "429" => "Yandex rate limit; try again later",
            _ => "Download link failed; try again",
        });
    }
    let size = std::fs::metadata(temp).map(|m| m.len()).unwrap_or(0);
    if size == 0 {
        return Err("Yandex returned an empty file");
    }
    if size > MAX_BYTES {
        return Err("Download exceeds 128 MiB");
    }
    let _ = tx.send(YandexUpdate {
        track: track.to_owned(),
        bytes: size,
    });
    Ok(())
}

/// Only Yandex-owned HTTPS hosts without port or userinfo, like Luna.
fn allowed_url(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("https://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains('@') || authority.contains(':') {
        return false;
    }
    let host = authority.to_ascii_lowercase();
    ["yandex.net", "yandex.ru", "yandex.com", "yandexcloud.net"]
        .iter()
        .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
}

fn hex_decode(value: &str) -> Option<Vec<u8>> {
    if value.is_empty()
        || !value.len().is_multiple_of(2)
        || !value.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    let mut out = Vec::with_capacity(value.len() / 2);
    for pair in value.as_bytes().chunks(2) {
        let high = (pair[0] as char).to_ascii_lowercase();
        let low = (pair[1] as char).to_ascii_lowercase();
        let digit = |c: char| c.to_digit(16).map(|d| d as u8);
        out.push(digit(high)? * 16 + digit(low)?);
    }
    Some(out)
}

/// Decrypts the downloaded stream in place. Yandex keys are 32/48/64 hex
/// characters (AES-128/192/256) with a zero 128-bit counter, exactly like
/// WebCrypto's AES-CTR in the Luna pipeline.
fn decrypt_file(path: &Path, key_hex: &str) -> Result<(), &'static str> {
    let key = hex_decode(key_hex).ok_or("Invalid AES key from Yandex")?;
    match key.len() {
        16 => decrypt_with(Aes128::new_from_slice(&key), path),
        24 => decrypt_with(Aes192::new_from_slice(&key), path),
        32 => decrypt_with(Aes256::new_from_slice(&key), path),
        _ => Err("Invalid AES key from Yandex"),
    }
}

fn decrypt_with<C: BlockCipherEncrypt>(
    result: Result<C, aes::cipher::InvalidLength>,
    path: &Path,
) -> Result<(), &'static str> {
    let cipher = result.map_err(|_| "Invalid AES key from Yandex")?;
    let mut input = std::fs::File::open(path).map_err(|_| "Cannot read the encrypted audio")?;
    let mut output = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(|_| "Cannot write the decrypted audio")?;
    let mut counter = [0u8; 16];
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = input
            .read(&mut buf)
            .map_err(|_| "Cannot read the encrypted audio")?;
        if n == 0 {
            break;
        }
        ctr_decrypt::<C>(&cipher, &mut buf[..n], &mut counter);
        output
            .write_all(&buf[..n])
            .map_err(|_| "Cannot write the decrypted audio")?;
    }
    Ok(())
}

/// XORs `data` with the AES-CTR keystream starting at `counter`, which
/// advances as one big-endian 128-bit integer per full block.
fn ctr_decrypt<C: BlockCipherEncrypt>(cipher: &C, data: &mut [u8], counter: &mut [u8; 16]) {
    let full = data.len() / 16 * 16;
    for chunk in data[..full].chunks_mut(16) {
        let mut block = Block::<C>::try_from(&counter[..]).expect("counter is one block");
        cipher.encrypt_block(&mut block);
        xor(chunk, &block);
        increment(counter);
    }
    if full < data.len() {
        let mut block = Block::<C>::try_from(&counter[..]).expect("counter is one block");
        cipher.encrypt_block(&mut block);
        xor(&mut data[full..], &block);
    }
}

fn xor(data: &mut [u8], keystream: &[u8]) {
    for (byte, key) in data.iter_mut().zip(keystream) {
        *byte ^= *key;
    }
}

fn increment(counter: &mut [u8; 16]) {
    for byte in counter.iter_mut().rev() {
        let (value, carry) = byte.overflowing_add(1);
        *byte = value;
        if !carry {
            break;
        }
    }
}

/// Remuxes the decrypted audio into a real FLAC container with the same tag
/// set Luna writes, so the library recognises the Luna track ID and F7
/// matching treats the download as the original.
fn remux(input: &Path, output: &Path, row: &Row) -> Result<(), &'static str> {
    let mut command = Command::new("ffmpeg");
    command.args([
        "-nostdin",
        "-xerror",
        "-y",
        "-protocol_whitelist",
        "file",
        "-format_whitelist",
        "mp3,aac,flac,mov",
        "-i",
    ]);
    command.arg(input);
    command.args(["-map", "0:a:0", "-c:a", "copy"]);
    let mut tags = vec![
        ("title", row.title.clone()),
        ("artist", row.artist.clone()),
        ("album", row.album.clone()),
        ("encoded_by", "Volna".to_owned()),
        (
            "comment",
            format!("Luna track ID: {}; source: original", row.id),
        ),
    ];
    if let Some(genre) = &row.genre {
        tags.push(("genre", genre.clone()));
    }
    if let Some(track) = row.track {
        tags.push(("track", track.to_string()));
    }
    if let Some(year) = row.year {
        tags.push(("date", year.to_string()));
    }
    if let Some(release_date) = &row.release_date {
        tags.push(("releaseDate", release_date.clone()));
    }
    for (key, value) in tags {
        if !value.is_empty() {
            command.arg("-metadata").arg(format!("{key}={value}"));
        }
    }
    command.arg(output);
    let status = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|_| "Remuxing requires ffmpeg")?;
    if status.success() {
        Ok(())
    } else {
        Err("ffmpeg could not process the audio")
    }
}

/// Publishes the verified FLAC under a clean name; a name clash with a valid
/// same-ID file means the download already happened, any other clash gets an
/// `[id]` suffix like Luna's reserved-name fallback.
fn publish(
    output: &Path,
    destination: &Path,
    row: &Row,
    stem: &str,
) -> Result<String, &'static str> {
    let target = destination.join(format!("{stem}.flac"));
    match std::fs::hard_link(output, &target) {
        Ok(()) => Ok(format!("Downloaded {}", display_name(&target))),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            if crate::catalog::verify_flac(&target, &row.id, row.duration_ms).is_ok() {
                Ok("Already local · verified FLAC".into())
            } else {
                let alt = destination.join(format!("{stem} [{}].flac", row.id));
                std::fs::hard_link(output, &alt)
                    .map(|_| format!("Downloaded {}", display_name(&alt)))
                    .map_err(|_| "Cannot publish FLAC. Check permissions and hard link support")
            }
        }
        Err(_) => Err("Cannot publish FLAC. Check permissions and hard link support"),
    }
}

fn display_name(path: &Path) -> String {
    path.file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("FLAC")
        .to_owned()
}

/// Filesystem-safe stem: `Artist - Title`, letters and common punctuation
/// kept, everything else collapsed to spaces, 180 characters max.
fn file_stem(row: &Row) -> String {
    let raw = format!("{} - {}", row.artist, row.title);
    let mut out = String::with_capacity(raw.len());
    let mut space = true;
    for ch in raw.chars() {
        if ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.' | '(' | ')' | ',' | '&' | '\'') {
            out.push(ch);
            space = false;
        } else if !space {
            out.push(' ');
            space = true;
        }
    }
    let trimmed: String = out.trim().chars().take(180).collect();
    if trimmed.is_empty() {
        "track".into()
    } else {
        trimmed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str) -> Row {
        Row {
            id: id.into(),
            title: "Empire State Of Mind".into(),
            artist: "Jay-Z, Alicia Keys".into(),
            album: "The Hits Collection Volume One".into(),
            duration_ms: 276_920,
            local: crate::catalog::Match::Missing,
            genre: Some("rap".into()),
            year: Some(2010),
            track: Some(9),
            release_date: Some("2010-11-22T00:00:00+03:00".into()),
        }
    }

    #[test]
    fn sign_matches_the_desktop_client_vectors() {
        assert_eq!(
            sign(
                1_700_000_000,
                "417474",
                "lossless",
                "flacflac-mp4",
                "encraw"
            ),
            "g78Aq31wlB0lRm7nQ9bCHJdranZrjRSvNmDSdzZ5EjQ"
        );
        assert_eq!(
            sign(1_699_999_999, "123", "nq", "mp3", "encraw"),
            "riixtZUMMVXLR5GTE4R5JJTo13ayL2MInVbr8Vu7Vac"
        );
    }

    #[test]
    fn aes_ctr_matches_known_vectors() {
        // AES-128, zero counter (NIST SP 800-38A style vector).
        let key = hex_decode("2b7e151628aed2a6abf7158809cf4f3c").unwrap();
        let cipher = Aes128::new_from_slice(&key).unwrap();
        let mut data =
            hex_decode("6bc1bee22e409f96e93d7e117393172aae2d8a571e03ac9c9eb76fac45af8e51").unwrap();
        let mut counter = [0u8; 16];
        ctr_decrypt::<Aes128>(&cipher, &mut data, &mut counter);
        assert_eq!(
            data,
            hex_decode("1636d5ee34f80625d77f8e56ca884345f93ff7172ab212233043091582dde197").unwrap()
        );
        // AES-256, five blocks from a zero counter; the ciphertext was
        // generated with Python cryptography's CTR mode.
        let key =
            hex_decode("603deb1015ca71be2b73aef0857d77811f352c073b6108d72d9810a30914dff4").unwrap();
        let cipher = Aes256::new_from_slice(&key).unwrap();
        let mut data = hex_decode("8ea94863ba8fe940fe7032d13083bf7e3f38940a1579b3875e60c37ceb91dfb527c63f97d00036c49c1dfb9161c39afcbe9218a879799e723852f46d728e8f3e").unwrap();
        ctr_decrypt::<Aes256>(&cipher, &mut data, &mut [0u8; 16]);
        assert_eq!(
            data,
            hex_decode("6bc1bee22e409f96e93d7e117393172aae2d8a571e03ac9c9eb76fac45af8e5130c81c46a35ce411e5fbc1191a0a52eff69f2445df4f9b17ad2b417be66c3710")
                .unwrap()
        );
        // Counter starting at all-ones must wrap through zero like WebCrypto.
        let key = hex_decode("2b7e151628aed2a6abf7158809cf4f3c").unwrap();
        let cipher = Aes128::new_from_slice(&key).unwrap();
        let mut data =
            hex_decode("6bc1bee22e409f96e93d7e117393172aae2d8a571e03ac9c9eb76fac45af8e51").unwrap();
        let mut counter = [0xffu8; 16];
        ctr_decrypt::<Aes128>(&cipher, &mut data, &mut counter);
        assert_eq!(
            data,
            hex_decode("e13338e36cb71962e00d020b4cedbd86d3dae15b04bb352fa0f59febfcb4da3e").unwrap()
        );
    }

    #[test]
    fn partial_tail_uses_the_current_counter_block() {
        let key = hex_decode("2b7e151628aed2a6abf7158809cf4f3c").unwrap();
        let cipher = Aes128::new_from_slice(&key).unwrap();
        // Two full blocks (counters 0 and 1) plus one tail byte; the tail
        // must use the third keystream block, counter 2, whose first byte
        // is 0x97 (generated with Python cryptography's CTR mode).
        let mut data =
            hex_decode("6bc1bee22e409f96e93d7e117393172aae2d8a571e03ac9c9eb76fac45af8e51").unwrap();
        data.push(0x42);
        let mut counter = [0u8; 16];
        ctr_decrypt::<Aes128>(&cipher, &mut data, &mut counter);
        // The full blocks match vector one; the tail byte is XORed with the
        // counter-2 keystream.
        assert_eq!(
            &data[..32],
            &hex_decode("1636d5ee34f80625d77f8e56ca884345f93ff7172ab212233043091582dde197")
                .unwrap()[..]
        );
        assert_eq!(data[32], 0x42 ^ 0x97);
        // A partial tail must not advance the counter.
        let mut expected = [0u8; 16];
        expected[15] = 2;
        assert_eq!(counter, expected);
    }

    #[test]
    fn decrypt_file_rejects_bad_keys() {
        let dir = std::env::temp_dir().join(format!("volna-yandex-key-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("audio.part");
        std::fs::write(&path, b"payload").unwrap();
        assert!(decrypt_file(&path, "zz").is_err());
        assert!(decrypt_file(&path, "2b7e").is_err()); // valid hex, wrong length
        // CTR is symmetric: decrypting twice with a fresh counter restores the input.
        assert!(decrypt_file(&path, &"0".repeat(32)).is_ok());
        assert!(decrypt_file(&path, &"0".repeat(32)).is_ok());
        assert_eq!(std::fs::read(&path).unwrap(), b"payload");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn allowed_urls_stay_on_yandex_hosts() {
        assert!(allowed_url(
            "https://strm-m9-136.strm.yandex.net/music-v2/crypt/x"
        ));
        assert!(allowed_url("https://yandex.net/a"));
        assert!(!allowed_url("http://strm.yandex.net/a"));
        assert!(!allowed_url("https://strm.yandex.net.evil.com/a"));
        assert!(!allowed_url("https://evil.com/yandex.net"));
        assert!(!allowed_url("https://user@yandex.net/a"));
        assert!(!allowed_url("https://yandex.net:443/a"));
        assert!(!allowed_url("file:///etc/passwd"));
    }

    #[test]
    fn file_info_parses_and_rejects_downgrades() {
        let body = br#"{"result":{"downloadInfo":{"trackId":417474,"codec":"FLAC-MP4","key":"535611fbbdf9dd589a821022050c6048","url":"https://strm-m9.strm.yandex.net/one","urls":["https://strm-m9.strm.yandex.net/one","https://strm-m10.strm.yandex.net/two"]}}}"#;
        let file = parse_file_info(body, "417474").unwrap();
        assert_eq!(file.codec, "flac-mp4");
        assert_eq!(
            file.key.as_deref(),
            Some("535611fbbdf9dd589a821022050c6048")
        );
        assert_eq!(file.urls.len(), 2);
        // A preview answer must fail loudly instead of downloading mp3.
        let preview = br#"{"downloadInfo":{"trackId":"417474","codec":"mp3","urls":["https://strm.yandex.net/x"]}}"#;
        assert!(matches!(
            parse_file_info(preview, "417474"),
            Err(FileError::Fatal(_))
        ));
        // Another track's payload is retried, never accepted.
        let other = br#"{"downloadInfo":{"trackId":999,"codec":"flac","urls":["https://strm.yandex.net/x"]}}"#;
        assert!(matches!(
            parse_file_info(other, "417474"),
            Err(FileError::Retry(_))
        ));
    }

    #[test]
    fn token_validation_and_file() {
        let dir = std::env::temp_dir().join(format!("volna-yandex-token-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(load_token(&dir).is_err());
        std::fs::write(dir.join("yandex_token"), " y0__test-token.9 \n").unwrap();
        assert_eq!(load_token(&dir).unwrap(), "y0__test-token.9");
        std::fs::write(dir.join("yandex_token"), "bad token\n").unwrap();
        assert!(load_token(&dir).is_err());
        std::fs::write(dir.join("yandex_token"), "x".repeat(300)).unwrap();
        assert!(load_token(&dir).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_stem_sanitizes_names() {
        let sample = row("417474");
        assert_eq!(
            file_stem(&sample),
            "Jay-Z, Alicia Keys - Empire State Of Mind"
        );
        let mut weird = row("1");
        weird.artist = "А/Б\u{7f}".into();
        weird.title = String::new();
        // The separator survives because the title is empty; it is trimmed
        // of surrounding spaces but not of punctuation.
        assert_eq!(file_stem(&weird), "А Б -");
        let mut long = row("2");
        long.title = "x".repeat(400);
        assert_eq!(file_stem(&long).chars().count(), 180);
    }

    #[test]
    fn download_refuses_bad_rows_before_network() {
        let dir = std::env::temp_dir().join(format!("volna-yandex-row-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut bad = row("not-an-id");
        assert!(download(&bad, &dir, &dir, tx.clone()).is_err());
        bad = row("417474");
        bad.duration_ms = 0;
        assert!(download(&bad, &dir, &dir, tx.clone()).is_err());
        let missing = dir.join("nope");
        let good = row("417474");
        assert!(download(&good, &missing, &dir, tx).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
