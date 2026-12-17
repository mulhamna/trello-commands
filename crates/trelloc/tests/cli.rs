//! Runs the real `trelloc` binary against a wiremock server.

use std::process::{Command, Output, Stdio};

use serde_json::{json, Value};
use wiremock::{
    matchers::{method, path, query_param},
    Mock, MockServer, ResponseTemplate,
};

struct Env {
    dir: tempfile::TempDir,
    base: Option<String>,
}

impl Env {
    /// With a server: a logged-in profile (fake key/token, cached member).
    fn new(base: Option<String>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        if base.is_some() {
            std::fs::create_dir_all(dir.path().join("config")).unwrap();
            std::fs::write(
                dir.path().join("config/config.toml"),
                r#"current_profile = "default"

[profiles.default]
api_key = "clikey"
token = "clitoken"
member_id = "me1"
username = "me"
full_name = "Me Myself"
default_board = "5f0000000000000000000001"
"#,
            )
            .unwrap();
        }
        Self { dir, base }
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_trelloc"));
        c.args(args)
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("TRELLO_CONFIG_DIR", self.dir.path().join("config"))
            .env("TRELLO_CACHE_DIR", self.dir.path().join("cache"))
            .env("TRELLO_TIMEZONE", "UTC")
            .stdin(Stdio::null());
        if let Some(b) = &self.base {
            c.env("TRELLO_BASE_URL", b);
        }
        c
    }

    async fn run(&self, args: &[&str]) -> Output {
        let mut c = self.cmd(args);
        tokio::task::spawn_blocking(move || c.output().unwrap())
            .await
            .unwrap()
    }
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).to_string()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).to_string()
}

const BOARD: &str = "5f0000000000000000000001";

fn snapshot() -> Value {
    json!({
        "id": BOARD, "name": "Roadmap", "shortLink": "AbCd0001", "url": "https://trello.com/b/AbCd0001",
        "lists": [
            { "id": "l1", "name": "To Do", "pos": 1 },
            { "id": "l2", "name": "Doing", "pos": 2 }
        ],
        "labels": [{ "id": "lb1", "name": "bug", "color": "red" }],
        "members": [{ "id": "me1", "username": "me", "fullName": "Me Myself" }],
        "customFields": []
    })
}

async fn mount_board(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path(format!("/boards/{BOARD}")))
        .and(query_param("lists", "open"))
        .respond_with(ResponseTemplate::new(200).set_body_json(snapshot()))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/boards/{BOARD}/cards")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            { "id": "c1", "idList": "l1" }, { "id": "c2", "idList": "l1" }, { "id": "c3", "idList": "l2" }
        ])))
        .mount(server)
        .await;
}

async fn members_me_calls(server: &MockServer) -> usize {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.url.path() == "/members/me")
        .count()
}

#[tokio::test(flavor = "multi_thread")]
async fn version() {
    let o = Env::new(None).run(&["--version"]).await;
    assert!(o.status.success());
    assert!(stdout(&o).starts_with("trelloc "));
}

#[tokio::test(flavor = "multi_thread")]
async fn auth_status_without_config() {
    let o = Env::new(None).run(&["auth", "status", "--json"]).await;
    assert!(o.status.success(), "{o:?}");
    let v: Value = serde_json::from_str(&stdout(&o)).unwrap();
    assert_eq!(v["token"], Value::Null);
    assert_eq!(v["verified"], Value::Null);
}

#[tokio::test(flavor = "multi_thread")]
async fn missing_credentials_exit_code_3() {
    let o = Env::new(None).run(&["board", "list"]).await;
    assert_eq!(o.status.code(), Some(3), "{}", stderr(&o));
}

#[tokio::test(flavor = "multi_thread")]
async fn whoami_uses_the_cache() {
    let server = MockServer::start().await;
    let env = Env::new(Some(server.uri()));
    let o = env.run(&["whoami", "--json"]).await;
    assert!(o.status.success(), "{}", stderr(&o));
    let v: Value = serde_json::from_str(&stdout(&o)).unwrap();
    assert_eq!(v["username"], "me");
    assert_eq!(members_me_calls(&server).await, 0);

    Mock::given(method("GET"))
        .and(path("/members/me"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "id": "me1", "username": "me2", "fullName": "Renamed" })),
        )
        .expect(1)
        .mount(&server)
        .await;
    let o = env.run(&["whoami", "--refresh", "--json"]).await;
    assert!(o.status.success(), "{}", stderr(&o));
    let o = env.run(&["whoami", "--json"]).await;
    let v: Value = serde_json::from_str(&stdout(&o)).unwrap();
    assert_eq!(v["username"], "me2", "refresh re-cached the member");
}

#[tokio::test(flavor = "multi_thread")]
async fn board_view_hits_the_snapshot_cache_the_second_time() {
    let server = MockServer::start().await;
    mount_board(&server).await;
    let env = Env::new(Some(server.uri()));
    let o = env.run(&["board", "view", "--json"]).await;
    assert!(o.status.success(), "{}", stderr(&o));
    let v: Value = serde_json::from_str(&stdout(&o)).unwrap();
    assert_eq!(v["lists"][0]["cards"], 2);
    assert_eq!(v["lists"][1]["name"], "Doing");

    env.run(&["board", "view", BOARD]).await;
    let snapshot_calls = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == format!("/boards/{BOARD}"))
        .count();
    assert_eq!(snapshot_calls, 1);
    assert_eq!(members_me_calls(&server).await, 0);
    for r in server.received_requests().await.unwrap() {
        assert!(!r.url.as_str().contains("clitoken") && !r.url.as_str().contains("clikey"));
        assert!(r.url.query_pairs().all(|(k, _)| k != "key" && k != "token"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tree_batches_list_reads() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/members/me/organizations"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            { "id": "w1", "name": "acme", "displayName": "Acme" }
        ])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/members/me/boards"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            { "id": BOARD, "name": "Roadmap", "shortLink": "AbCd0001", "idOrganization": "w1" }
        ])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/batch"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            { "200": [{ "id": "l1", "name": "To Do" }, { "id": "l2", "name": "Doing" }] }
        ])))
        .expect(1)
        .mount(&server)
        .await;
    let o = Env::new(Some(server.uri())).run(&["tree"]).await;
    assert!(o.status.success(), "{}", stderr(&o));
    let out = stdout(&o);
    assert!(
        out.contains("Acme") && out.contains("Roadmap") && out.contains("Doing"),
        "{out}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn unknown_board_exit_code_4_with_suggestion() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/members/me/organizations"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/members/me/boards"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            { "id": BOARD, "name": "Roadmap", "shortLink": "AbCd0001" }
        ])))
        .mount(&server)
        .await;
    let o = Env::new(Some(server.uri()))
        .run(&["board", "view", "Roadmp"])
        .await;
    assert_eq!(o.status.code(), Some(4));
    assert!(
        stderr(&o).contains("did you mean: Roadmap"),
        "{}",
        stderr(&o)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn comment_delete_rejects_a_card_on_an_inactive_board() {
    let server = MockServer::start().await;
    let env = Env::new(Some(server.uri()));
    std::fs::write(
        env.dir.path().join("config/board-access.toml"),
        "[profiles.default]\nSelected = [\"another-board\"]\n",
    )
    .unwrap();

    Mock::given(method("GET"))
        .and(path("/actions/action1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "action1", "type": "commentCard", "data": { "card": { "id": "card1" } }
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/cards/card1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "card1", "idBoard": BOARD
        })))
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/actions/action1"))
        .respond_with(ResponseTemplate::new(204))
        .expect(0)
        .mount(&server)
        .await;

    let o = env.run(&["comment", "delete", "action1", "--yes"]).await;
    assert!(
        !o.status.success(),
        "stdout: {}\nstderr: {}",
        stdout(&o),
        stderr(&o)
    );
    assert!(stderr(&o).contains("inactive"), "{}", stderr(&o));
    assert!(server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .all(|request| request.method.as_str() != "DELETE"));
}

#[tokio::test(flavor = "multi_thread")]
async fn api_write_refuses_without_yes() {
    let server = MockServer::start().await;
    let o = Env::new(Some(server.uri()))
        .run(&["api", "POST", "/cards", "--query", "name=x"])
        .await;
    assert!(!o.status.success());
    assert!(stderr(&o).contains("--yes"), "{}", stderr(&o));
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn api_is_rejected_for_restricted_board_access() {
    let server = MockServer::start().await;
    let env = Env::new(Some(server.uri()));
    std::fs::write(
        env.dir.path().join("config/board-access.toml"),
        "[profiles.default]\nSelected = []\n",
    )
    .unwrap();
    let o = env.run(&["api", "GET", "/members/me"]).await;
    assert!(!o.status.success());
    assert!(
        stderr(&o).contains("raw API requests are disabled while board access is restricted"),
        "{}",
        stderr(&o)
    );
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn board_access_all_persists_to_selected_profile_noninteractively() {
    let env = Env::new(None);
    let o = env.run(&["board", "access", "all"]).await;
    assert!(o.status.success(), "{}", stderr(&o));
    let policy = std::fs::read_to_string(env.dir.path().join("config/board-access.toml")).unwrap();
    assert!(policy.contains("All"), "{policy}");
}

#[tokio::test(flavor = "multi_thread")]
async fn attachment_download_uses_selected_profile_and_resolves_card_number() {
    let server = MockServer::start().await;
    let env = Env::new(Some(server.uri()));
    let card = "6a0000000000000000000001";
    let attachment = "6a0000000000000000000002";
    let bytes = b"\0\xff\x80original file\r\n";
    std::fs::write(
        env.dir.path().join("config/config.toml"),
        format!(
            "current_profile = \"default\"\n[profiles.default]\napi_key = \"wrongkey\"\ntoken = \"wrongtoken\"\n\
             [profiles.download]\napi_key = \"downloadkey\"\ntoken = \"downloadtoken\"\ndefault_board = \"{BOARD}\"\n"
        ),
    )
    .unwrap();
    std::fs::write(
        env.dir.path().join("config/board-access.toml"),
        format!(
            "[profiles.default]\nSelected = []\n[profiles.download]\nSelected = [\"{BOARD}\"]\n"
        ),
    )
    .unwrap();
    for (route, body) in [
        (
            format!("/boards/{BOARD}/cards/all"),
            json!([{"id": card, "idShort": 42}]),
        ),
        (
            format!("/cards/{card}"),
            json!({"id": card, "idBoard": BOARD}),
        ),
        (
            format!("/cards/{card}/attachments/{attachment}"),
            json!({
                "fileName": "original", "isUpload": true, "bytes": bytes.len()
            }),
        ),
    ] {
        Mock::given(method("GET"))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;
    }
    Mock::given(method("GET"))
        .and(path(format!(
            "/cards/{card}/attachments/{attachment}/download/original"
        )))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.to_vec()))
        .mount(&server)
        .await;
    let args = [
        "--profile",
        "download",
        "attachment",
        "download",
        "#42",
        attachment,
        "--output",
        "original file.mp4",
        "--json",
        "--yes",
    ];
    let mut cmd = env.cmd(&args);
    cmd.current_dir(env.dir.path());
    let o = tokio::task::spawn_blocking(move || cmd.output().unwrap())
        .await
        .unwrap();
    assert!(o.status.success(), "{}", stderr(&o));
    let result: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(result["path"], "original file.mp4");
    assert_eq!(result["bytes"], bytes.len());
    assert_eq!(
        std::fs::read(env.dir.path().join("original file.mp4")).unwrap(),
        bytes
    );

    // Even --yes cannot replace an existing output file.
    let mut cmd = env.cmd(&args);
    cmd.current_dir(env.dir.path());
    let o = tokio::task::spawn_blocking(move || cmd.output().unwrap())
        .await
        .unwrap();
    assert!(!o.status.success());
    assert_eq!(
        std::fs::read(env.dir.path().join("original file.mp4")).unwrap(),
        bytes
    );
    for request in server.received_requests().await.unwrap() {
        assert_eq!(
            request.headers["authorization"],
            r#"OAuth oauth_consumer_key="downloadkey", oauth_token="downloadtoken""#
        );
        assert!(!request.url.as_str().contains("downloadkey"));
        assert!(!request.url.as_str().contains("downloadtoken"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn storage_errors_keep_signed_urls_out_of_cli_diagnostics() {
    let api = MockServer::start().await;
    let storage = MockServer::start().await;
    let env = Env::new(Some(api.uri()));
    let route = "/cards/AbCd1234/attachments/attachment";
    let signature = "example-storage-signature";
    let url = format!("{}/file?signature={signature}", storage.uri());
    // A released port refuses connections on every OS. A bound socket that
    // never listens is refused on Linux but silently dropped on macOS, which
    // turns the refusal into a timeout.
    let closed = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let refused = format!("http://{closed}/file?signature={signature}");
    Mock::given(path(route))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "fileName": "original", "isUpload": true
        })))
        .mount(&api)
        .await;
    let output = env.dir.path().join("saved");
    for (location, response, timeout_secs, context) in [
        (
            &url,
            ResponseTemplate::new(429).set_body_json(json!({"message": url})),
            "30",
            "429",
        ),
        // A redirect loop makes the transport fail before returning a response.
        (
            &url,
            ResponseTemplate::new(302).insert_header("location", url.as_str()),
            "30",
            "redirected resource",
        ),
        (
            &url,
            ResponseTemplate::new(200).set_delay(std::time::Duration::from_secs(10)),
            "1",
            "timed out",
        ),
        (
            &refused,
            ResponseTemplate::new(200),
            "30",
            "connection failed",
        ),
    ] {
        let _redirect = Mock::given(path(format!("{route}/download/original")))
            .respond_with(ResponseTemplate::new(302).insert_header("location", location.as_str()))
            .expect(1) // One API request per command, even when storage returns 429.
            .mount_as_scoped(&api)
            .await;
        let _response = Mock::given(path("/file"))
            .respond_with(response)
            .mount_as_scoped(&storage)
            .await;
        let mut cmd = env.cmd(&[
            "attachment",
            "download",
            "AbCd1234",
            "attachment",
            "-o",
            output.to_str().unwrap(),
        ]);
        cmd.env("TRELLO_TIMEOUT_SECS", timeout_secs);
        let o = tokio::task::spawn_blocking(move || cmd.output().unwrap())
            .await
            .unwrap();
        assert!(!o.status.success());
        let error = stderr(&o);
        assert!(error.contains(context), "{error}");
        assert!(!error.contains(signature));
        assert!(!output.exists());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn attachment_download_rejects_cards_outside_the_profile_board_selection() {
    let server = MockServer::start().await;
    let env = Env::new(Some(server.uri()));
    std::fs::write(
        env.dir.path().join("config/board-access.toml"),
        "[profiles.default]\nSelected = []\n",
    )
    .unwrap();
    Mock::given(path("/cards/AbCd1234"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"idBoard": BOARD})))
        .expect(1)
        .mount(&server)
        .await;
    let output = env.dir.path().join("saved");
    let o = env
        .run(&[
            "attachment",
            "download",
            "https://trello.com/c/AbCd1234/example",
            "attachment",
            "-o",
            output.to_str().unwrap(),
        ])
        .await;
    assert!(!o.status.success());
    assert!(!output.exists());
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

// macOS (APFS) rejects file names that are not valid UTF-8 with EILSEQ.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn attachment_download_json_accepts_non_utf8_output_paths() {
    use std::os::unix::ffi::OsStringExt;

    let server = MockServer::start().await;
    let env = Env::new(Some(server.uri()));
    let route = "/cards/AbCd1234/attachments/attachment";
    Mock::given(path(route))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "fileName": "original", "isUpload": true, "bytes": 4
        })))
        .mount(&server)
        .await;
    Mock::given(path(format!("{route}/download/original")))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"file".to_vec()))
        .mount(&server)
        .await;
    let output = env
        .dir
        .path()
        .join(std::ffi::OsString::from_vec(b"file-\xff".to_vec()));
    let mut cmd = env.cmd(&["attachment", "download", "AbCd1234", "attachment", "--json"]);
    cmd.arg("--output").arg(&output);
    let o = tokio::task::spawn_blocking(move || cmd.output().unwrap())
        .await
        .unwrap();
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(std::fs::read(&output).unwrap(), b"file");
    let result: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(result["path"], output.to_string_lossy().as_ref());
    assert_eq!(result["bytes"], 4);
}

#[tokio::test(flavor = "multi_thread")]
async fn config_set_and_get() {
    let env = Env::new(None);
    let o = env
        .run(&["config", "set", "timezone", "Asia/Jakarta"])
        .await;
    assert!(o.status.success(), "{}", stderr(&o));
    let o = env.run(&["config", "get", "timezone"]).await;
    assert_eq!(stdout(&o).trim(), "Asia/Jakarta");
    let o = env.run(&["config", "set", "timezone", "Mars/Base"]).await;
    assert!(!o.status.success());
}

#[tokio::test(flavor = "multi_thread")]
async fn card_list_defaults_to_the_default_board() {
    let server = MockServer::start().await;
    mount_board(&server).await;
    Mock::given(method("GET"))
        .and(path("/batch"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            { "200": [
                { "id": "6a0000000000000000000001", "idShort": 1, "name": "Ship it", "idBoard": BOARD, "idList": "l2",
                  "idMembers": ["me1"], "labels": [{ "id": "lb1", "name": "bug", "color": "red" }],
                  "due": "2026-10-20T00:00:00.000Z" }
            ] }
        ])))
        .mount(&server)
        .await;
    let o = Env::new(Some(server.uri())).run(&["card", "list"]).await;
    assert!(o.status.success(), "{}", stderr(&o));
    let out = stdout(&o);
    for want in ["AbCd0001#1", "Ship it", "Doing", "@me", "bug", "2026-10-20"] {
        assert!(out.contains(want), "{want} missing in:\n{out}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn card_delete_refuses_without_yes() {
    let server = MockServer::start().await;
    let o = Env::new(Some(server.uri()))
        .run(&["card", "delete", "AbCd1234"])
        .await;
    assert!(!o.status.success());
    assert!(stderr(&o).contains("--yes"), "{}", stderr(&o));
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn comment_add_reads_stdin_dash_text_from_arg() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/cards/AbCd1234/actions/comments"))
        .and(wiremock::matchers::body_json(
            json!({ "text": "Done in staging" }),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({ "id": "a9", "type": "commentCard", "date": "2026-10-14T00:00:00.000Z" }),
        ))
        .expect(1)
        .mount(&server)
        .await;
    let o = Env::new(Some(server.uri()))
        .run(&["comment", "add", "AbCd1234", "Done in staging"])
        .await;
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(stdout(&o).contains("a9"));
}

#[tokio::test(flavor = "multi_thread")]
async fn bulk_dry_run_makes_no_writes() {
    let server = MockServer::start().await;
    mount_board(&server).await;
    Mock::given(method("GET"))
        .and(path("/batch"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            { "200": [
                { "id": "6a0000000000000000000001", "idShort": 1, "name": "One", "idBoard": BOARD, "idList": "l1" },
                { "id": "6a0000000000000000000002", "idShort": 2, "name": "Two", "idBoard": BOARD, "idList": "l1" }
            ] }
        ])))
        .mount(&server)
        .await;
    let o = Env::new(Some(server.uri()))
        .run(&[
            "card",
            "bulk",
            "move",
            "--list",
            "To Do",
            "--to",
            "Doing",
            "--dry-run",
        ])
        .await;
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(
        stdout(&o).contains("2 card(s) match; would move to Doing"),
        "{}",
        stdout(&o)
    );
    assert!(server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .all(|r| r.method.as_str() == "GET"));
}

#[tokio::test(flavor = "multi_thread")]
async fn summary_counts_per_list() {
    let server = MockServer::start().await;
    mount_board(&server).await;
    Mock::given(method("GET"))
        .and(path(format!("/boards/{BOARD}/cards/open")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            { "id": "6a0000000000000000000001", "idList": "l1", "idMembers": ["me1"], "due": "2020-01-01T00:00:00.000Z" },
            { "id": "6a0000000000000000000002", "idList": "l2" }
        ])))
        .mount(&server)
        .await;
    let o = Env::new(Some(server.uri()))
        .run(&["summary", "--json"])
        .await;
    assert!(o.status.success(), "{}", stderr(&o));
    let v: Value = serde_json::from_str(&stdout(&o)).unwrap();
    assert_eq!(v["total"], 2);
    assert_eq!(v["overdue"], 1);
    assert_eq!(v["no_due"], 1);
    assert_eq!(v["per_member"]["@me"], 1);
    assert_eq!(v["per_list"][1]["cards"], 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_install_claude_code_writes_no_credentials() {
    let server = MockServer::start().await;
    let env = Env::new(Some(server.uri()));
    let home = env.dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let mut c = env.cmd(&[
        "--profile",
        "default",
        "mcp",
        "install",
        "--client",
        "claude-code",
        "--command",
        env!("CARGO_BIN_EXE_trelloc"),
    ]);
    c.env("HOME", &home).env("USERPROFILE", &home);
    let o = tokio::task::spawn_blocking(move || c.output().unwrap())
        .await
        .unwrap();
    assert!(o.status.success(), "{}", stderr(&o));
    let written = std::fs::read_to_string(home.join(".claude.json")).unwrap();
    let v: Value = serde_json::from_str(&written).unwrap();
    let entry = &v["mcpServers"]["trelloc"];
    assert_eq!(entry["args"], json!(["mcp", "serve"]));
    assert_eq!(entry["env"]["TRELLO_PROFILE"], "default");
    for (i, secret) in ["clikey", "clitoken", "TRELLO_TOKEN", "TRELLO_API_KEY"]
        .iter()
        .enumerate()
    {
        assert!(
            !written.contains(secret),
            "credential #{i} leaked into .claude.json"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_install_generic_json_prints_snippet() {
    let o = Env::new(None)
        .run(&["mcp", "install", "--client", "generic-json"])
        .await;
    assert!(o.status.success(), "{}", stderr(&o));
    let v: Value = serde_json::from_str(&stdout(&o)).unwrap();
    assert_eq!(v["mcpServers"]["trelloc"]["args"], json!(["mcp", "serve"]));
}
