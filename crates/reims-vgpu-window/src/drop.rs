//! Collects a window's SDL file or text drop and forwards it to the local host bridge.

use std::fmt::Write as _;
use std::io::{self, Write as _};
use std::net::{SocketAddr, TcpStream};
use std::sync::OnceLock;
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::time::Duration;

use crate::geometry::{self, Rect};

/// Maximum number of files forwarded in a single drop.
const MAX_DROP_PATHS: usize = 256;

/// Maximum joined UTF-8 text size forwarded in a single drop.
const MAX_DROP_TEXT_BYTES: usize = 128 << 10;

/// Drop contents and guest-image coordinates for one completed host drop.
#[derive(Debug)]
pub(crate) struct DropPayload {
    /// Guest display port that received the drop.
    pub display_index: u64,
    /// Horizontal position, clamped to the guest image.
    pub norm_x: f64,
    /// Vertical position, clamped to the guest image.
    pub norm_y: f64,
    /// Whether the original position was inside the guest image.
    pub in_image: bool,
    /// Host paths in the order SDL delivered them.
    pub paths: Vec<String>,
    /// Joined text for a drop without files.
    pub text: Option<String>,
}

/// Maps a window point to the guest image, using its center when geometry is unavailable.
pub(crate) fn normalize_point(point: Option<(f64, f64)>, image: Rect) -> (f64, f64, bool) {
    let Some((x, y)) = point else {
        return (0.5, 0.5, false);
    };
    if ![x, y, image.x, image.y, image.width, image.height]
        .into_iter()
        .all(f64::is_finite)
        || image.width <= 0.0
        || image.height <= 0.0
    {
        return (0.5, 0.5, false);
    }
    (
        ((x - image.x) / image.width).clamp(0.0, 1.0),
        ((y - image.y) / image.height).clamp(0.0, 1.0),
        geometry::contains(image, (x, y)),
    )
}

/// Drop state for one SDL window, active from begin or the first file, text or position.
#[derive(Debug, Default)]
pub(crate) struct DropBatch {
    /// Host paths collected for this batch.
    paths: Option<Vec<String>>,
    /// Nonempty input chunks in delivery order, bounded before joining.
    texts: Option<Vec<String>>,
    /// Joined bytes consumed, saturated at the limit once a chunk is truncated.
    text_bytes: usize,
    /// Most recent finite position, in SDL window coordinates.
    last_pos: Option<(f64, f64)>,
}

impl DropBatch {
    /// Starts a new batch, discarding an unfinished drop.
    pub(crate) fn begin(&mut self) {
        self.paths = Some(Vec::new());
        self.texts = None;
        self.text_bytes = 0;
        self.last_pos = None;
    }

    /// Records the most recent usable position.
    pub(crate) fn position(&mut self, x: f64, y: f64) {
        if x.is_finite() && y.is_finite() {
            self.last_pos = Some((x, y));
        }
    }

    /// Accepts a file even if SDL omitted begin, taking its position as a fallback.
    pub(crate) fn file(&mut self, path: String, pos: Option<(f64, f64)>) {
        if path.is_empty() {
            return;
        }
        let paths = self.paths.get_or_insert_with(Vec::new);
        if paths.len() < MAX_DROP_PATHS {
            paths.push(path);
        }
        if self.last_pos.is_none()
            && let Some((x, y)) = pos
        {
            self.position(x, y);
        }
    }

    /// Collects UTF-8 text up to the byte limit, including separators between chunks.
    pub(crate) fn text(&mut self, chunk: String, pos: Option<(f64, f64)>) {
        if chunk.is_empty() {
            return;
        }
        if self.last_pos.is_none()
            && let Some((x, y)) = pos
        {
            self.position(x, y);
        }
        if self.text_bytes == MAX_DROP_TEXT_BYTES {
            return;
        }
        let separator = usize::from(self.texts.is_some());
        let remaining = MAX_DROP_TEXT_BYTES - self.text_bytes - separator;
        let texts = self.texts.get_or_insert_with(Vec::new);
        if chunk.len() > remaining {
            let kept = &chunk[..chunk.floor_char_boundary(remaining)];
            if !kept.is_empty() {
                texts.push(kept.to_owned());
            }
            self.text_bytes = MAX_DROP_TEXT_BYTES;
        } else {
            self.text_bytes += separator + chunk.len();
            texts.push(chunk);
        }
    }

    /// Finishes this batch and yields its files or text and normalized drop position.
    pub(crate) fn complete(
        &mut self,
        display_index: u64,
        image: Rect,
        pos: Option<(f64, f64)>,
    ) -> Option<DropPayload> {
        let point = self.last_pos.take().or(pos);
        let paths = self.paths.take().unwrap_or_default();
        let texts = self.texts.take();
        self.text_bytes = 0;
        let text = if paths.is_empty() {
            Some(texts.filter(|chunks| !chunks.is_empty())?.join("\n"))
        } else {
            None
        };
        let (norm_x, norm_y, in_image) = normalize_point(point, image);
        Some(DropPayload {
            display_index,
            norm_x,
            norm_y,
            in_image,
            paths,
            text,
        })
    }

    /// Discards drop contents and position when the window closes.
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }
}

/// Appends one quoted string with RFC 8259 escapes.
fn push_json_string(json: &mut String, value: &str) {
    json.push('"');
    for ch in value.chars() {
        match ch {
            '"' => json.push_str("\\\""),
            '\\' => json.push_str("\\\\"),
            '\u{8}' => json.push_str("\\b"),
            '\u{c}' => json.push_str("\\f"),
            '\n' => json.push_str("\\n"),
            '\r' => json.push_str("\\r"),
            '\t' => json.push_str("\\t"),
            '\0'..='\u{1f}' => {
                // Writing to a String is infallible.
                let _ = write!(json, "\\u{:04x}", u32::from(ch));
            }
            _ => json.push(ch),
        }
    }
    json.push('"');
}

/// Encodes a file or text drop as UTF-8 JSON.
pub(crate) fn encode_drop_json(payload: &DropPayload) -> String {
    let mut json = format!(
        r#"{{"display_index":{},"norm_x":{},"norm_y":{},"in_image":{}"#,
        payload.display_index, payload.norm_x, payload.norm_y, payload.in_image,
    );
    if !payload.paths.is_empty() {
        json.push_str(r#","paths":["#);
        for (i, path) in payload.paths.iter().enumerate() {
            if i != 0 {
                json.push(',');
            }
            push_json_string(&mut json, path);
        }
        json.push(']');
    } else if let Some(text) = &payload.text {
        json.push_str(r#","text":"#);
        push_json_string(&mut json, text);
    }
    json.push('}');
    json
}

/// Parses the explicit IPv4 loopback endpoint used by the host drop bridge.
fn parse_loopback_drop_url(raw: &str) -> Option<(SocketAddr, String)> {
    let rest = raw.strip_prefix("http://127.0.0.1:")?;
    let (port, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/v1/host-drop"),
    };
    if !port.bytes().all(|b| b.is_ascii_digit())
        || path.bytes().any(|b| b.is_ascii_control() || b == b' ')
    {
        return None;
    }
    let port: u16 = port.parse().ok()?;
    (port != 0).then(|| (SocketAddr::from(([127, 0, 0, 1], port)), path.to_owned()))
}

/// SDL's bounded queue to the HTTP worker.
static DROP_TX: OnceLock<SyncSender<DropPayload>> = OnceLock::new();

/// Starts the HTTP worker when the runtime provides a valid local URL and bearer token.
#[cfg_attr(
    not(any(target_os = "linux", target_os = "windows")),
    expect(
        dead_code,
        reason = "only the SDL thread starts the host drop forwarder"
    )
)]
pub(crate) fn install_host_drop_forwarder() {
    let Ok(url) = std::env::var("REIMS_GO_DROP_URL") else {
        return;
    };
    let Ok(token) = std::env::var("REIMS_GO_DROP_TOKEN") else {
        return;
    };
    if token.is_empty() || token.contains(['\r', '\n']) || DROP_TX.get().is_some() {
        return;
    }
    let Some((addr, path)) = parse_loopback_drop_url(&url) else {
        log::warn!(target: "reims_vgpu_window", "ignoring invalid REIMS_GO_DROP_URL");
        return;
    };
    let (tx, rx) = mpsc::sync_channel(16);
    match std::thread::Builder::new()
        .name("reims-vgpu.drop".into())
        .spawn(move || {
            for payload in rx {
                if let Err(err) = post_loopback_drop(addr, &path, &token, &payload) {
                    log::warn!(target: "reims_vgpu_window", "could not forward file drop: {err}");
                }
            }
        }) {
        Ok(_) => {
            let _ = DROP_TX.set(tx);
        }
        Err(err) => log::warn!(target: "reims_vgpu_window", "could not start drop worker: {err}"),
    }
}

/// Enqueues a drop without waiting for network I/O or queue space on the UI thread.
pub(crate) fn submit(payload: DropPayload) {
    if let Some(tx) = DROP_TX.get()
        && let Err(TrySendError::Full(_)) = tx.try_send(payload)
    {
        log::warn!(target: "reims_vgpu_window", "file drop queue is full");
    }
}

/// Posts one complete JSON payload to the authenticated IPv4 loopback bridge.
fn post_loopback_drop(
    addr: SocketAddr,
    path: &str,
    token: &str,
    payload: &DropPayload,
) -> io::Result<()> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(500))?;
    stream.set_write_timeout(Some(Duration::from_millis(2000)))?;
    let body = encode_drop_json(payload);
    write!(
        stream,
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(body.as_bytes())
}

/// Offline tests for window drops and the host bridge protocol.
#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::net::TcpListener;

    /// Guest image offset from the window edges.
    const IMAGE: Rect = Rect {
        x: 10.0,
        y: 20.0,
        width: 40.0,
        height: 80.0,
    };

    /// Coordinates use half-open image bounds and clamp outside those bounds.
    #[test]
    fn normalizes_window_points() {
        for (point, expected) in [
            ((20.0, 80.0), (0.25, 0.75, true)),
            ((10.0, 20.0), (0.0, 0.0, true)),
            ((50.0, 100.0), (1.0, 1.0, false)),
            ((0.0, 120.0), (0.0, 1.0, false)),
        ] {
            assert_eq!(normalize_point(Some(point), IMAGE), expected);
        }
        let center = (0.5, 0.5, false);
        for point in [None, Some((f64::NAN, 40.0)), Some((20.0, f64::INFINITY))] {
            assert_eq!(normalize_point(point, IMAGE), center);
        }
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            for image in [
                Rect {
                    width: bad,
                    ..IMAGE
                },
                Rect {
                    height: bad,
                    ..IMAGE
                },
            ] {
                assert_eq!(normalize_point(Some((20.0, 80.0)), image), center);
            }
        }
    }

    /// Position events override file and completion coordinates, retaining file order.
    #[test]
    #[allow(clippy::expect_used)]
    fn batch_completes_with_latest_position() {
        let mut batch = DropBatch::default();
        batch.begin();
        batch.file("first".into(), Some((50.0, 100.0)));
        batch.position(20.0, 80.0);
        batch.position(f64::NAN, 90.0);
        batch.file("second".into(), Some((40.0, 30.0)));
        let p = batch
            .complete(42, IMAGE, Some((30.0, 60.0)))
            .expect("two files");
        assert_eq!(p.display_index, 42);
        assert_eq!(p.paths, ["first", "second"]);
        assert_eq!((p.norm_x, p.norm_y, p.in_image), (0.25, 0.75, true));
        assert!(batch.complete(42, IMAGE, None).is_none());
    }

    /// Missing begin, invalid file coordinates, completion fallback and reset are independent.
    #[test]
    #[allow(clippy::expect_used)]
    fn handles_partial_batches() {
        let mut batch = DropBatch::default();
        batch.file("".into(), Some((10.0, 20.0)));
        batch.file("first".into(), Some((1.0, f64::NAN)));
        batch.file("second".into(), Some((20.0, 80.0)));
        batch.file("third".into(), Some((40.0, 30.0)));
        let p = batch.complete(1, IMAGE, None).expect("file-only drop");
        assert_eq!(p.paths, ["first", "second", "third"]);
        assert_eq!((p.norm_x, p.norm_y, p.in_image), (0.25, 0.75, true));
        batch.file("abandoned".into(), Some((20.0, 80.0)));
        batch.begin();
        assert!(batch.complete(1, IMAGE, None).is_none());
        batch.file("closed".into(), Some((20.0, 80.0)));
        batch.reset();
        assert!(batch.complete(1, IMAGE, None).is_none());
        batch.position(20.0, 80.0);
        assert!(batch.complete(1, IMAGE, None).is_none());
        batch.file("next".into(), None);
        let p = batch
            .complete(2, IMAGE, Some((60.0, 60.0)))
            .expect("fresh drop");
        assert_eq!((p.norm_x, p.norm_y, p.in_image), (1.0, 0.5, false));
    }

    /// Oversized drops retain the first 256 paths in order.
    #[test]
    #[allow(clippy::expect_used)]
    fn caps_paths() {
        let mut batch = DropBatch::default();
        for i in 0..260 {
            batch.file(i.to_string(), None);
        }
        let p = batch.complete(0, IMAGE, None).expect("bounded drop");
        assert_eq!(p.paths, (0..256).map(|i| i.to_string()).collect::<Vec<_>>());
    }

    /// URL drops keep their position and subsequent batches join chunks in order.
    #[test]
    #[allow(clippy::expect_used)]
    fn collects_url_and_multiline_text() {
        let mut batch = DropBatch::default();
        let url = "https://example.org/路径";
        batch.text(url.into(), Some((20.0, 80.0)));
        let p = batch.complete(1, IMAGE, None).expect("URL drop");
        assert_eq!(p.text.as_deref(), Some(url));
        assert!(p.paths.is_empty());
        assert_eq!((p.norm_x, p.norm_y, p.in_image), (0.25, 0.75, true));

        batch.text("abandoned".into(), None);
        batch.begin();
        batch.text("one\ntwo".into(), None);
        batch.text(String::new(), None);
        batch.text("three".into(), None);
        let p = batch.complete(1, IMAGE, None).expect("multiline drop");
        assert_eq!(p.text.as_deref(), Some("one\ntwo\nthree"));
    }

    /// A split UTF-8 character ends collection even when a smaller chunk would fit.
    #[test]
    #[allow(clippy::expect_used)]
    fn truncates_text_at_utf8_boundary() {
        let mut batch = DropBatch::default();
        let prefix = "a".repeat(MAX_DROP_TEXT_BYTES - 6);
        batch.text(prefix.clone(), None);
        batch.text("界界".into(), None);
        batch.text("x".into(), None);
        let p = batch.complete(0, IMAGE, None).expect("bounded text drop");
        assert_eq!(p.text, Some(format!("{prefix}\n界")));

        let prefix = "a".repeat(MAX_DROP_TEXT_BYTES - 3);
        batch.text(prefix.clone(), None);
        batch.text("界".into(), None);
        let p = batch.complete(0, IMAGE, None).expect("two bytes remaining");
        assert_eq!(p.text, Some(prefix));
    }

    /// Files take precedence over text regardless of arrival order.
    #[test]
    #[allow(clippy::expect_used)]
    fn files_take_precedence() {
        let mut batch = DropBatch::default();
        batch.text("before".into(), None);
        batch.file("path".into(), None);
        batch.text("after".into(), None);
        let p = batch.complete(0, IMAGE, None).expect("mixed drop");
        assert_eq!(p.paths, ["path"]);
        assert_eq!(p.text, None);
        assert!(batch.complete(0, IMAGE, None).is_none());
    }

    /// Text JSON preserves Unicode and escapes quotes, backslashes and newlines.
    #[test]
    fn encodes_json_text() {
        let p = DropPayload {
            text: Some("你好 \"\\\n".into()),
            paths: Vec::new(),
            ..sample()
        };
        assert_eq!(
            encode_drop_json(&p),
            concat!(
                r#"{"display_index":17,"norm_x":0.25,"norm_y":0.75,"in_image":true,"#,
                r#""text":"你好 \"\\\n"}"#,
            )
        );
    }

    /// An example drop containing Unicode, delimiters and control characters.
    fn sample() -> DropPayload {
        DropPayload {
            display_index: 17,
            norm_x: 0.25,
            norm_y: 0.75,
            in_image: true,
            text: None,
            paths: vec![
                r"D:\Downloads\测试.pdf".into(),
                "\"\u{8}\u{c}\n\r\t\0\u{10}".into(),
            ],
        }
    }

    /// Checks UTF-8 preservation and each class of RFC 8259 escape.
    #[test]
    fn encodes_json_paths() {
        assert_eq!(
            encode_drop_json(&sample()),
            concat!(
                r#"{"display_index":17,"norm_x":0.25,"norm_y":0.75,"in_image":true,"paths":["#,
                r#""D:\\Downloads\\测试.pdf","\"\b\f\n\r\t\u0000\u0010"]}"#,
            )
        );
    }

    /// Only the literal loopback host, a numeric nonzero port and a safe path are accepted.
    #[test]
    fn validates_loopback_urls() {
        let addr = SocketAddr::from(([127, 0, 0, 1], 42));
        assert_eq!(
            parse_loopback_drop_url("http://127.0.0.1:42"),
            Some((addr, "/v1/host-drop".into()))
        );
        assert_eq!(
            parse_loopback_drop_url("http://127.0.0.1:42/drop?q=1"),
            Some((addr, "/drop?q=1".into()))
        );
        for raw in [
            "https://127.0.0.1:42/drop",
            "http://localhost:42/drop",
            "http://127.0.0.2:42/drop",
            "http://[::1]:42/drop",
            "http://127.0.0.1:/drop",
            "http://127.0.0.1:0/drop",
            "http://127.0.0.1:65536/drop",
            "http://127.0.0.1:+42/drop",
            "http://127.0.0.1:42@evil/drop",
            "http://127.0.0.1:42/a b",
            "http://127.0.0.1:42/a\rheader",
            "http://127.0.0.1:42/a\nheader",
            " http://127.0.0.1:42",
            "http://127.0.0.1:42/drop\r\n",
        ] {
            assert!(parse_loopback_drop_url(raw).is_none(), "{raw:?}");
        }
    }

    /// A real loopback peer receives the authenticated request and exact UTF-8 byte count.
    #[test]
    #[allow(clippy::expect_used)]
    fn posts_the_complete_drop_to_loopback() -> io::Result<()> {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let payload = sample();
        post_loopback_drop(
            listener.local_addr()?,
            "/custom/drop",
            "test-token",
            &payload,
        )?;
        let (mut stream, _) = listener.accept()?;
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        let mut request = String::new();
        stream.read_to_string(&mut request)?;
        let (headers, body) = request.split_once("\r\n\r\n").expect("HTTP headers");
        assert_eq!(headers.lines().next(), Some("POST /custom/drop HTTP/1.1"));
        for field in [
            "Host: 127.0.0.1",
            "Authorization: Bearer test-token",
            "Content-Type: application/json",
            "Connection: close",
        ] {
            assert!(headers.lines().any(|line| line == field), "{field}");
        }
        assert!(
            headers
                .lines()
                .any(|line| line == format!("Content-Length: {}", body.len()))
        );
        assert_eq!(body, encode_drop_json(&payload));
        Ok(())
    }
}
