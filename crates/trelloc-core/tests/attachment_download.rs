//! Original attachment bytes, authentication and safe local output.

mod common;

use common::*;
use serde_json::json;
use std::{
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};
use trelloc_core::{TrelloClient, TrelloConfig, TrelloError};
use wiremock::{matchers::path, Mock, MockServer, Request, ResponseTemplate};

const CARD: &str = "AbCd1234";
const ATTACHMENT: &str = "5f0000000000000000000001";
const METADATA: &str = "/cards/AbCd1234/attachments/5f0000000000000000000001";
const DOWNLOAD: &str = "/cards/AbCd1234/attachments/5f0000000000000000000001/download/original";

async fn metadata(server: &MockServer, name: &str, size: Option<usize>, upload: bool) {
    Mock::given(path(METADATA))
        .and(OAuthHeader)
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "fileName": upload.then_some(name), "bytes": size, "isUpload": upload,
            "name": "Renamed display title", "url": "https://example.invalid/untrusted"
        })))
        .mount(server)
        .await;
}

/// Reads one request head from a raw fixture socket and returns its path.
async fn request_path(socket: &mut BufReader<TcpStream>) -> String {
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") {
        assert!(socket.read_line(&mut head).await.unwrap() > 0);
    }
    head.split(' ').nth(1).unwrap().to_string()
}

const CHUNK: &[u8] = b"0123456789";
const CHUNK_GAP: Duration = Duration::from_millis(250);

/// Wiremock sends each body at once, so this raw server streams it instead.
/// It answers attachment metadata with JSON and any other path with `chunks`
/// copies of `CHUNK`, `CHUNK_GAP` apart. With `stall`, it promises one more
/// byte and then holds the connection open.
async fn streaming_server(chunks: usize, stall: bool) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let mut socket = BufReader::new(socket);
                let path = request_path(&mut socket).await;
                let socket = socket.get_mut();
                let head = |len: usize| {
                    format!("HTTP/1.1 200 OK\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n")
                };
                if path == METADATA {
                    let body = json!({"fileName": "original", "isUpload": true}).to_string();
                    let response = head(body.len()) + &body;
                    socket.write_all(response.as_bytes()).await.unwrap();
                    return;
                }
                let len = chunks * CHUNK.len() + usize::from(stall);
                socket.write_all(head(len).as_bytes()).await.unwrap();
                for _ in 0..chunks {
                    tokio::time::sleep(CHUNK_GAP).await;
                    socket.write_all(CHUNK).await.unwrap();
                }
                if stall {
                    std::future::pending::<()>().await;
                }
            });
        }
    });
    base
}

/// Downloads from a `streaming_server` with a one-second timeout, either
/// directly or through a Trello redirect to the server as external storage.
async fn stream_download(
    chunks: usize,
    stall: bool,
    redirected: bool,
    output: &Path,
) -> trelloc_core::Result<u64> {
    let raw = streaming_server(chunks, stall).await;
    let api = MockServer::start().await;
    metadata(&api, "original", None, true).await;
    Mock::given(path(DOWNLOAD))
        .respond_with(ResponseTemplate::new(302).insert_header("location", format!("{raw}/file")))
        .mount(&api)
        .await;
    let mut config =
        TrelloConfig::with_credentials(KEY, TOKEN, if redirected { api.uri() } else { raw });
    config.timeout_secs = 1;
    TrelloClient::new(&config)
        .unwrap()
        .download_attachment(CARD, ATTACHMENT, output)
        .await
}

#[tokio::test]
async fn slow_steady_downloads_outlast_the_timeout() {
    for redirected in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("saved");
        // Eight chunks take two seconds, but never go quiet for one.
        stream_download(8, false, redirected, &output)
            .await
            .unwrap();
        assert_eq!(std::fs::read(output).unwrap(), CHUNK.repeat(8));
    }
}

#[tokio::test]
async fn stalled_downloads_time_out_without_publishing_a_file() {
    for redirected in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("saved");
        let download = stream_download(1, true, redirected, &output);
        let result = tokio::time::timeout(Duration::from_secs(10), download)
            .await
            .expect("a stalled download must time out");
        assert!(
            matches!(&result, Err(TrelloError::Http(e)) if e.is_timeout()),
            "{result:?}"
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}

#[tokio::test]
async fn original_bytes_are_preserved_for_binary_json_text_and_empty_files() {
    for bytes in [
        b"\0\0\0\x18ftypmp42\0\xff\x80\r\n".as_slice(),
        b"{\n  \"z\": 1.00, \"a\": true\n}\n",
        b"\xef\xbb\xbftext\r\nnext line\r\n",
        b"",
    ] {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("saved");
        metadata(&server, "original", Some(bytes.len()), true).await;
        Mock::given(path(DOWNLOAD))
            .and(OAuthHeader)
            .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.to_vec()))
            .expect(1)
            .mount(&server)
            .await;
        let saved = client(&server)
            .download_attachment(CARD, ATTACHMENT, &output)
            .await
            .unwrap();
        assert_eq!(saved, bytes.len() as u64);
        assert_eq!(std::fs::read(&output).unwrap(), bytes);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        assert_no_credentials_in_urls(&server).await;
    }
}

#[tokio::test]
async fn filename_is_encoded_as_one_path_segment() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let name = "original % # ?/é.mp4";
    metadata(&server, name, Some(4), true).await;
    Mock::given(move |request: &Request| {
        let prefix = format!("{METADATA}/download/");
        let Some(segment) = request.url.path().strip_prefix(&prefix) else {
            return false;
        };
        !segment.contains('/')
            && percent_encoding::percent_decode_str(segment)
                .decode_utf8()
                .is_ok_and(|decoded| decoded == name)
    })
    .and(OAuthHeader)
    .respond_with(ResponseTemplate::new(200).set_body_bytes(b"file".to_vec()))
    .expect(1)
    .mount(&server)
    .await;
    client(&server)
        .download_attachment(CARD, ATTACHMENT, &dir.path().join("chosen-name"))
        .await
        .unwrap();
}

#[tokio::test]
async fn content_encoding_does_not_transform_original_bytes() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    // A gzip stream containing an empty file.
    let bytes = b"\x1f\x8b\x08\0\0\0\0\0\0\x03\x03\0\0\0\0\0\0\0\0\0";
    metadata(&server, "original", Some(bytes.len()), true).await;
    Mock::given(path(DOWNLOAD))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-encoding", "gzip")
                .set_body_bytes(bytes.to_vec()),
        )
        .mount(&server)
        .await;
    let output = dir.path().join("saved");
    client(&server)
        .download_attachment(CARD, ATTACHMENT, &output)
        .await
        .unwrap();
    assert_eq!(std::fs::read(output).unwrap(), bytes);
}

#[tokio::test]
async fn interrupted_response_never_publishes_a_file() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    metadata(&server, "original", None, true).await;
    // A raw storage fixture is needed here: wiremock/Hyper rejects responses
    // whose declared body length differs from the actual body before sending.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let storage_url = format!("http://{}/file", listener.local_addr().unwrap());
    let storage = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = BufReader::new(socket);
        request_path(&mut socket).await;
        socket
            .get_mut()
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\nConnection: close\r\n\r\npartial",
            )
            .await
            .unwrap();
        // Closing sends EOF before the promised response body is complete.
    });
    Mock::given(path(DOWNLOAD))
        .respond_with(ResponseTemplate::new(302).insert_header("location", storage_url))
        .mount(&server)
        .await;
    let mut config = cfg(&server, &dir);
    config.timeout_secs = 1;
    let c = TrelloClient::new(&config).unwrap();
    assert!(matches!(
        c.download_attachment(CARD, ATTACHMENT, &dir.path().join("saved"))
            .await,
        Err(TrelloError::Http(e)) if e.is_decode()
    ));
    storage.await.unwrap();
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn retries_rate_limits_and_observes_headers() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    metadata(&server, "original", Some(4), true).await;
    let calls = AtomicUsize::new(0);
    Mock::given(path(DOWNLOAD))
        .and(OAuthHeader)
        .respond_with(move |_: &Request| {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                ResponseTemplate::new(429).set_body_string("API_TOKEN_LIMIT_EXCEEDED")
            } else {
                ResponseTemplate::new(200)
                    .insert_header("x-rate-limit-api-token-remaining", "37")
                    .set_body_bytes(b"file".to_vec())
            }
        })
        .expect(2)
        .mount(&server)
        .await;
    let c = client(&server);
    c.download_attachment(CARD, ATTACHMENT, &dir.path().join("saved"))
        .await
        .unwrap();
    assert_eq!(c.limiter().remaining().0, Some(37));
}

#[tokio::test]
async fn http_errors_never_publish_a_file() {
    for status in [401, 404, 429, 500, 206] {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        metadata(&server, "original", None, true).await;
        Mock::given(path(DOWNLOAD))
            .respond_with(ResponseTemplate::new(status).set_body_string("API_TOKEN_LIMIT_EXCEEDED"))
            .mount(&server)
            .await;
        let error = client(&server)
            .download_attachment(CARD, ATTACHMENT, &dir.path().join("saved"))
            .await
            .unwrap_err();
        match status {
            401 => assert!(matches!(error, TrelloError::Auth(_))),
            404 => assert!(matches!(error, TrelloError::NotFound(_))),
            429 => assert!(
                matches!(error, TrelloError::RateLimit { limit } if limit == "API_TOKEN_LIMIT_EXCEEDED")
            ),
            _ => assert!(matches!(error, TrelloError::Api { status: s, .. } if s == status)),
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}

#[tokio::test]
async fn external_links_and_invalid_metadata_are_rejected_before_download() {
    for (name, upload) in [("original", false), ("", true), ("..", true)] {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        metadata(&server, name, None, upload).await;
        assert!(matches!(
            client(&server)
                .download_attachment(CARD, ATTACHMENT, &dir.path().join("saved"))
                .await,
            Err(TrelloError::Invalid(_))
        ));
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}

#[tokio::test]
async fn identifiers_cannot_escape_the_attachment_route() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    for id in [
        "",
        "..",
        "../other/download",
        "id?key=secret",
        "id#fragment",
    ] {
        assert!(matches!(
            client(&server)
                .download_attachment(CARD, id, &dir.path().join("saved"))
                .await,
            Err(TrelloError::Invalid(_))
        ));
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn size_mismatch_removes_partial_output() {
    for expected in [2, 10] {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        metadata(&server, "original", Some(expected), true).await;
        Mock::given(path(DOWNLOAD))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"partial".to_vec()))
            .mount(&server)
            .await;
        assert!(matches!(
            client(&server)
                .download_attachment(CARD, ATTACHMENT, &dir.path().join("saved"))
                .await,
            Err(TrelloError::Io(e)) if e.kind() == std::io::ErrorKind::InvalidData
        ));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}

#[tokio::test]
async fn existing_output_is_never_overwritten() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("saved");
    std::fs::write(&output, b"keep this file").unwrap();
    assert!(matches!(
        client(&server).download_attachment(CARD, ATTACHMENT, &output).await,
        Err(TrelloError::Io(e)) if e.kind() == std::io::ErrorKind::AlreadyExists
    ));
    assert_eq!(std::fs::read(output).unwrap(), b"keep this file");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn concurrently_created_output_is_never_overwritten() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("saved");
    let competing_output = output.clone();
    metadata(&server, "original", None, true).await;
    Mock::given(path(DOWNLOAD))
        .respond_with(move |_: &Request| {
            std::fs::write(&competing_output, b"keep concurrent file").unwrap();
            ResponseTemplate::new(200).set_body_bytes(b"downloaded file".to_vec())
        })
        .expect(1)
        .mount(&server)
        .await;
    assert!(matches!(
        client(&server).download_attachment(CARD, ATTACHMENT, &output).await,
        Err(TrelloError::Io(e)) if e.kind() == std::io::ErrorKind::AlreadyExists
    ));
    assert_eq!(std::fs::read(output).unwrap(), b"keep concurrent file");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn dangling_output_symlink_is_never_followed_or_replaced() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("saved");
    let target = dir.path().join("missing");
    std::os::unix::fs::symlink(&target, &output).unwrap();
    metadata(&server, "original", None, true).await;
    Mock::given(path(DOWNLOAD))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"file".to_vec()))
        .mount(&server)
        .await;
    assert!(client(&server)
        .download_attachment(CARD, ATTACHMENT, &output)
        .await
        .is_err());
    assert_eq!(std::fs::read_link(output).unwrap(), target);
    assert!(!target.exists());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn redirects_preserve_bytes_without_forwarding_credentials_to_storage() {
    let server = MockServer::start().await;
    let storage = MockServer::start().await;
    let files = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let bytes = b"original\0\xff";
    metadata(&server, "original", Some(bytes.len()), true).await;
    Mock::given(path(DOWNLOAD))
        .and(OAuthHeader)
        .respond_with(ResponseTemplate::new(302).insert_header("location", "/same-host"))
        .mount(&server)
        .await;
    Mock::given(path("/same-host"))
        .and(OAuthHeader)
        .respond_with(ResponseTemplate::new(302).insert_header(
            "location",
            format!(
                "{}/signed?signature=temporary-download-signature",
                storage.uri().replace("127.0.0.1", "localhost")
            ),
        ))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/signed"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", "/same-storage"))
        .expect(1)
        .mount(&storage)
        .await;
    Mock::given(path("/same-storage"))
        .respond_with(
            ResponseTemplate::new(302).insert_header("location", format!("{}/file", files.uri())),
        )
        .expect(1)
        .mount(&storage)
        .await;
    Mock::given(path("/file"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.to_vec()))
        .expect(1)
        .mount(&files)
        .await;
    let output = dir.path().join("saved");
    client(&server)
        .download_attachment(CARD, ATTACHMENT, &output)
        .await
        .unwrap();
    assert_eq!(std::fs::read(output).unwrap(), bytes);
    for external in [&storage, &files] {
        for request in external.received_requests().await.unwrap() {
            assert!(!request.headers.contains_key("authorization"));
            assert!(!request.headers.contains_key("referer"));
        }
        assert_no_credentials_in_urls(external).await;
    }
    assert_no_credentials_in_urls(&server).await;
}
