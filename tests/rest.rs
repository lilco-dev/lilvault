use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
    response::Response,
};
use http_body_util::BodyExt;
use lilvault::{MAX_FILE_BYTES, config::Config, http, service::Service, vault::revision};
use serde_json::Value;
use std::{fs, os::unix::fs::symlink, sync::Arc};
use tempfile::TempDir;
use tower::ServiceExt;

// Deterministic credentials are fixtures only; never use them in a deployment.
const WRITER: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const READER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const OTHER: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
const ADMIN: &str = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";

struct Harness {
    root: TempDir,
    app: Router,
}
impl Harness {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        for name in ["a", "b"] {
            fs::create_dir(root.path().join(name)).unwrap();
        }
        fs::write(root.path().join("a/note.md"), "original").unwrap();
        fs::write(root.path().join("b/note.md"), "private b").unwrap();
        fs::create_dir(root.path().join("a/folder")).unwrap();
        fs::create_dir(root.path().join("a/.obsidian")).unwrap();
        fs::write(root.path().join("a/.obsidian/hidden.md"), "hidden fixture").unwrap();
        fs::write(root.path().join("a/image.png"), "not a note").unwrap();
        let text = format!(
            r#"
[[vaults]]
id = "a"
path = "{}"
[[vaults]]
id = "b"
path = "{}"
[[agents]]
name = "writer"
token_env = "WRITER"
permissions = ["a:read-write"]
[[agents]]
name = "reader"
token_env = "READER"
permissions = ["a:read"]
[[agents]]
name = "other"
token_env = "OTHER"
permissions = ["b:read-write"]
[[agents]]
name = "admin"
token_env = "ADMIN"
permissions = ["auth:manage"]
"#,
            root.path().join("a").display(),
            root.path().join("b").display()
        );
        let service = Service::from_config(Config::parse(&text).unwrap(), |key| match key {
            "WRITER" => Some(WRITER.into()),
            "READER" => Some(READER.into()),
            "OTHER" => Some(OTHER.into()),
            "ADMIN" => Some(ADMIN.into()),
            _ => None,
        })
        .unwrap();
        Self {
            root,
            app: http::router(Arc::new(service)),
        }
    }

    async fn request(
        &self,
        method: &str,
        uri: &str,
        token: Option<&str>,
        headers: &[(&str, &str)],
        body: impl Into<Body>,
    ) -> Response {
        let mut request = Request::builder().method(method).uri(uri);
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        self.app
            .clone()
            .oneshot(request.body(body.into()).unwrap())
            .await
            .unwrap()
    }
    async fn get(&self, path: &str, token: &str) -> Response {
        self.request("GET", path, Some(token), &[], Body::empty())
            .await
    }
    async fn put(&self, path: &str, token: &str, header: (&str, &str), content: &str) -> Response {
        self.request("PUT", path, Some(token), &[header], content.to_owned())
            .await
    }
}
async fn body(response: Response) -> Vec<u8> {
    response
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec()
}
async fn json(response: Response) -> Value {
    serde_json::from_slice(&body(response).await).unwrap()
}

#[tokio::test]
async fn health_and_authentication_are_separate() {
    let h = Harness::new();
    for path in ["/healthz", "/readyz"] {
        let r = h.request("GET", path, None, &[], Body::empty()).await;
        assert_eq!(r.status(), StatusCode::OK);
    }
    for token in [None, Some("wrong")] {
        let r = h
            .request("GET", "/v1/vaults", token, &[], Body::empty())
            .await;
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(r.headers()["www-authenticate"], "Bearer");
        assert_eq!(json(r).await["error"]["code"], "unauthorized");
    }
    let r = h
        .request(
            "GET",
            "/v1/vaults",
            Some(WRITER),
            &[("authorization", READER)],
            Body::empty(),
        )
        .await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn vaults_are_isolated_and_read_only_agents_cannot_write() {
    let h = Harness::new();
    let list = json(h.get("/v1/vaults", WRITER).await).await;
    assert_eq!(
        list["vaults"],
        serde_json::json!([{"id":"a","access":"read-write"}])
    );
    for id in ["b", "unknown"] {
        let r = h
            .get(&format!("/v1/vaults/{id}/files/note.md"), WRITER)
            .await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
    }
    assert_eq!(
        body(h.get("/v1/vaults/b/files/note.md", OTHER).await).await,
        b"private b"
    );
    let r = h
        .put(
            "/v1/vaults/a/files/new.md",
            READER,
            ("if-none-match", "*"),
            "no",
        )
        .await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        body(h.get("/v1/vaults/a/files/note.md", READER).await).await,
        b"original"
    );
}

#[tokio::test]
async fn listing_filters_internal_files_attachments_and_links() {
    let h = Harness::new();
    symlink(h.root.path().join("b"), h.root.path().join("a/link")).unwrap();
    let value = json(h.get("/v1/vaults/a/files", WRITER).await).await;
    assert_eq!(
        value["files"],
        serde_json::json!([
            {"path":"folder","type":"directory","size":0},
            {"path":"note.md","type":"file","size":8}
        ])
    );
    assert_eq!(
        json(h.get("/v1/vaults/a/files?path=folder", WRITER).await).await["files"],
        serde_json::json!([])
    );
}

#[tokio::test]
async fn create_read_and_revision_update_use_content_hashes() {
    let h = Harness::new();
    let path = "/v1/vaults/a/files/folder/new.md";
    let r = h.put(path, WRITER, ("if-none-match", "*"), "hello").await;
    assert_eq!(r.status(), StatusCode::CREATED);
    let etag = r.headers()["etag"].to_str().unwrap().to_owned();
    assert_eq!(etag, format!("\"{}\"", revision(b"hello")));
    let value = json(r).await;
    assert_eq!(value["local_write"], true);
    assert_eq!(value["cloud_sync"], "unknown");
    let r = h.get(path, WRITER).await;
    assert_eq!(r.headers()["etag"], etag);
    assert_eq!(r.headers()["content-type"], "text/markdown; charset=utf-8");
    assert_eq!(body(r).await, b"hello");
    assert_eq!(
        h.put(path, WRITER, ("if-none-match", "*"), "blind")
            .await
            .status(),
        StatusCode::PRECONDITION_FAILED
    );
    let r = h.put(path, WRITER, ("if-match", &etag), "updated").await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_ne!(r.headers()["etag"], etag);
    assert_eq!(
        h.put(path, WRITER, ("if-match", &etag), "stale")
            .await
            .status(),
        StatusCode::PRECONDITION_FAILED
    );
    assert_eq!(body(h.get(path, WRITER).await).await, b"updated");
    assert_eq!(
        fs::read_dir(h.root.path().join("a/folder"))
            .unwrap()
            .count(),
        1
    );
}

#[tokio::test]
async fn write_creates_missing_parents_and_missing_directories_list_empty() {
    let h = Harness::new();
    // A nonexistent directory lists empty, not not_found.
    let value = json(h.get("/v1/vaults/a/files?path=missing", WRITER).await).await;
    assert_eq!(value["files"], serde_json::json!([]));
    // Reading a missing note is still not_found.
    let r = h.get("/v1/vaults/a/files/deep/nest/note.md", WRITER).await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    // A nested write creates every missing parent directory.
    let r = h
        .put(
            "/v1/vaults/a/files/deep/nest/note.md",
            WRITER,
            ("if-none-match", "*"),
            "nested",
        )
        .await;
    assert_eq!(r.status(), StatusCode::CREATED);
    let value = json(h.get("/v1/vaults/a/files?path=deep/nest", WRITER).await).await;
    assert_eq!(
        value["files"],
        serde_json::json!([{"path":"deep/nest/note.md","type":"file","size":6}])
    );
    let value = json(h.get("/v1/vaults/a/files?path=deep", WRITER).await).await;
    assert_eq!(
        value["files"],
        serde_json::json!([{"path":"deep/nest","type":"directory","size":0}])
    );
    // A symlinked parent component is still rejected, not created through.
    symlink(h.root.path().join("b"), h.root.path().join("a/escape")).unwrap();
    let r = h
        .put(
            "/v1/vaults/a/files/escape/note.md",
            WRITER,
            ("if-none-match", "*"),
            "escape",
        )
        .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert_eq!(json(r).await["error"]["code"], "invalid_path");
    assert_eq!(
        fs::read_to_string(h.root.path().join("b/note.md")).unwrap(),
        "private b"
    );
}

#[tokio::test]
async fn preconditions_are_required_and_strict() {
    let h = Harness::new();
    let path = "/v1/vaults/a/files/new.md";
    assert_eq!(
        h.request("PUT", path, Some(WRITER), &[], "no")
            .await
            .status(),
        StatusCode::PRECONDITION_REQUIRED
    );
    for headers in [
        vec![("if-match", "*")],
        vec![("if-none-match", "bad")],
        vec![("if-none-match", "*"), ("if-match", "bad")],
        vec![("if-none-match", "*"), ("if-none-match", "*")],
    ] {
        let r = h.request("PUT", path, Some(WRITER), &headers, "no").await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        assert_eq!(json(r).await["error"]["code"], "invalid_request");
    }
    let etag = format!("\"{}\"", revision(b"absent"));
    assert_eq!(
        h.put(path, WRITER, ("if-match", &etag), "no")
            .await
            .status(),
        StatusCode::PRECONDITION_FAILED
    );
}

#[tokio::test]
async fn only_one_concurrent_writer_can_replace_a_revision() {
    let h = Harness::new();
    let path = "/v1/vaults/a/files/note.md";
    let etag = format!("\"{}\"", revision(b"original"));
    let (a, b) = tokio::join!(
        h.put(path, WRITER, ("if-match", &etag), "first"),
        h.put(path, WRITER, ("if-match", &etag), "second")
    );
    let mut statuses = [a.status().as_u16(), b.status().as_u16()];
    statuses.sort();
    assert_eq!(statuses, [200, 412]);
    let value = body(h.get(path, WRITER).await).await;
    assert!(value == b"first" || value == b"second");
}

#[tokio::test]
async fn rejects_encoded_traversal_hidden_paths_and_non_markdown() {
    let h = Harness::new();
    for path in [
        "../b/note.md",
        "%2e%2e/b/note.md",
        "%252e%252e/b/note.md",
        "%2Fetc/passwd.md",
        "folder/%2e%2e/note.md",
        ".obsidian/hidden.md",
        "folder//note.md",
        "folder%5Cnote.md",
        "note.md%00",
        "image.png",
        "folder/.hidden.md",
    ] {
        let r = h.get(&format!("/v1/vaults/a/files/{path}"), WRITER).await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST, "path={path}");
        assert_eq!(json(r).await["error"]["code"], "invalid_path");
    }
    assert_eq!(
        h.get("/v1/vaults/a/files?path=%2e%2e", WRITER)
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        h.get("/v1/vaults/a/files?unknown=1", WRITER).await.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        h.get("/v1/vaults/a/files/missing.md", WRITER)
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn rejects_symlinks_parent_symlinks_and_hard_links() {
    let h = Harness::new();
    let a = h.root.path().join("a");
    let b = h.root.path().join("b");
    symlink(b.join("note.md"), a.join("link.md")).unwrap();
    symlink(&b, a.join("parent")).unwrap();
    fs::hard_link(b.join("note.md"), a.join("hard.md")).unwrap();
    for path in ["link.md", "parent/note.md", "hard.md"] {
        let uri = format!("/v1/vaults/a/files/{path}");
        assert_eq!(h.get(&uri, WRITER).await.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            h.put(&uri, WRITER, ("if-none-match", "*"), "no")
                .await
                .status(),
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(fs::read_to_string(b.join("note.md")).unwrap(), "private b");
}

#[tokio::test]
async fn limits_bytes_and_rejects_invalid_utf8_without_writing() {
    let h = Harness::new();
    let path = "/v1/vaults/a/files/new.md";
    let r = h
        .request(
            "PUT",
            path,
            Some(WRITER),
            &[("if-none-match", "*")],
            vec![b'x'; MAX_FILE_BYTES + 1],
        )
        .await;
    assert_eq!(r.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(json(r).await["error"]["code"], "too_large");
    let r = h
        .request(
            "PUT",
            path,
            Some(WRITER),
            &[("if-none-match", "*")],
            vec![0xff],
        )
        .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert!(!h.root.path().join("a/new.md").exists());
    fs::write(
        h.root.path().join("a/big.md"),
        vec![b'x'; MAX_FILE_BYTES + 1],
    )
    .unwrap();
    assert_eq!(
        h.get("/v1/vaults/a/files/big.md", WRITER).await.status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    fs::write(h.root.path().join("a/bad.md"), [0xff]).unwrap();
    assert_eq!(
        h.get("/v1/vaults/a/files/bad.md", WRITER).await.status(),
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn unavailable_replaced_vault_fails_closed() {
    let h = Harness::new();
    fs::rename(h.root.path().join("a"), h.root.path().join("old-a")).unwrap();
    fs::create_dir(h.root.path().join("a")).unwrap();
    assert_eq!(
        h.get("/readyz", WRITER).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        h.get("/v1/vaults/a/files/note.md", WRITER).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        h.put(
            "/v1/vaults/a/files/new.md",
            WRITER,
            ("if-none-match", "*"),
            "no"
        )
        .await
        .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert!(!h.root.path().join("a/new.md").exists());
    assert_eq!(h.get("/healthz", WRITER).await.status(), StatusCode::OK);
}

#[tokio::test]
async fn routing_errors_are_json_and_delete_is_not_implemented_yet() {
    let h = Harness::new();
    for (method, path, status) in [
        ("GET", "/nope", StatusCode::NOT_FOUND),
        // DELETE exists but still requires an exact precondition header.
        (
            "DELETE",
            "/v1/vaults/a/files/note.md",
            StatusCode::PRECONDITION_REQUIRED,
        ),
    ] {
        let r = h
            .request(method, path, Some(WRITER), &[], Body::empty())
            .await;
        assert_eq!(r.status(), status);
        assert!(json(r).await["error"]["code"].is_string());
    }
}

#[tokio::test]
async fn delete_requires_exact_revision_and_enforces_permissions() {
    let h = Harness::new();
    let etag = h.get("/v1/vaults/a/files/note.md", WRITER).await.headers()["etag"]
        .to_str()
        .unwrap()
        .to_owned();
    // Deletion needs an exact If-Match; create-style and missing preconditions are rejected.
    assert_eq!(
        h.request(
            "DELETE",
            "/v1/vaults/a/files/note.md",
            Some(WRITER),
            &[("if-none-match", "*")],
            Body::empty()
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        h.request(
            "DELETE",
            "/v1/vaults/a/files/note.md",
            Some(WRITER),
            &[],
            Body::empty()
        )
        .await
        .status(),
        StatusCode::PRECONDITION_REQUIRED
    );
    let stale = format!("\"{}\"", revision(b"not-current"));
    assert_eq!(
        h.request(
            "DELETE",
            "/v1/vaults/a/files/note.md",
            Some(WRITER),
            &[("if-match", stale.as_str())],
            Body::empty()
        )
        .await
        .status(),
        StatusCode::PRECONDITION_FAILED
    );
    assert!(h.root.path().join("a/note.md").exists());
    // Read-only credentials and other-vault callers cannot delete.
    assert_eq!(
        h.request(
            "DELETE",
            "/v1/vaults/a/files/note.md",
            Some(READER),
            &[("if-match", etag.as_str())],
            Body::empty()
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        h.request(
            "DELETE",
            "/v1/vaults/a/files/note.md",
            Some(OTHER),
            &[("if-match", etag.as_str())],
            Body::empty()
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );
    let r = h
        .request(
            "DELETE",
            "/v1/vaults/a/files/note.md",
            Some(WRITER),
            &[("if-match", etag.as_str())],
            Body::empty(),
        )
        .await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(json(r).await["deleted"], true);
    assert!(!h.root.path().join("a/note.md").exists());
    assert_eq!(
        h.get("/v1/vaults/a/files/note.md", WRITER).await.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        h.request(
            "DELETE",
            "/v1/vaults/a/files/note.md",
            Some(WRITER),
            &[("if-match", etag.as_str())],
            Body::empty()
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn search_finds_filenames_and_content_within_authorized_vault() {
    let h = Harness::new();
    fs::write(
        h.root.path().join("a/folder/coffee.md"),
        "I enjoy Espresso daily",
    )
    .unwrap();
    fs::write(h.root.path().join("a/folder/tea.md"), "only water here").unwrap();
    fs::create_dir(h.root.path().join("a/secret-folder")).unwrap();
    fs::write(
        h.root.path().join("a/secret-folder/hidden.md"),
        "espresso secrets",
    )
    .unwrap();
    let value = json(h.get("/v1/vaults/a/search?q=espresso", WRITER).await).await;
    let matches = value["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 2);
    let paths: Vec<&str> = matches
        .iter()
        .map(|m| m["path"].as_str().unwrap())
        .collect();
    assert!(paths.contains(&"folder/coffee.md"));
    assert!(paths.contains(&"secret-folder/hidden.md"));
    let coffee = matches
        .iter()
        .find(|m| m["path"] == "folder/coffee.md")
        .unwrap();
    assert!(coffee["snippet"].as_str().unwrap().contains("espresso"));
    // Filename matches carry no snippet; internal .obsidian files stay
    // excluded while a visible file with the same stem is returned.
    let value = json(h.get("/v1/vaults/a/search?q=coffee", WRITER).await).await;
    assert_eq!(
        value["matches"],
        serde_json::json!([{"path":"folder/coffee.md","snippet":""}])
    );
    let value = json(h.get("/v1/vaults/a/search?q=hidden", WRITER).await).await;
    assert_eq!(
        value["matches"],
        serde_json::json!([{"path":"secret-folder/hidden.md","snippet":""}])
    );
    let value = json(h.get("/v1/vaults/a/search?q=fixture", WRITER).await).await;
    assert_eq!(value["matches"], serde_json::json!([]));
    // Authorization applies before results: other vaults and strangers see 404.
    assert_eq!(
        h.get("/v1/vaults/b/search?q=private", WRITER)
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        h.get("/v1/vaults/b/search?q=private", OTHER).await.status(),
        StatusCode::OK
    );
    // Bounds and empty queries fail closed.
    for uri in [
        "/v1/vaults/a/search",
        "/v1/vaults/a/search?q=",
        "/v1/vaults/a/search?q=x&limit=0",
        "/v1/vaults/a/search?q=x&limit=101",
    ] {
        let r = h.get(uri, WRITER).await;
        assert!(
            r.status() == StatusCode::BAD_REQUEST || r.status() == StatusCode::NOT_FOUND,
            "{uri}"
        );
    }
    let r = h
        .get("/v1/vaults/a/search?q=x&limit=1&extra=1", WRITER)
        .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    // Limit is honored for content matches.
    let value = json(
        h.get("/v1/vaults/a/search?q=espresso&limit=1", WRITER)
            .await,
    )
    .await;
    assert_eq!(value["matches"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn bases_are_first_class_files_and_query_frontmatter() {
    let h = Harness::new();
    // Representative formulas and view syntax from BibLib's published Literature.base.
    let base = r#"filters:
  and:
    - file.hasTag("literature_note")
formulas:
  firstAuthor: 'if(author && list(author).length > 0, list(author)[0].family, "Unknown")'
  authorsShort: 'if(!author || list(author).length == 0, "Unknown", if(list(author).length == 1, list(author)[0].family, list(author)[0].family + " et al."))'
  pubYear: 'if(year, year, if(issued && issued["date-parts"] && list(issued["date-parts"]).length > 0, list(issued["date-parts"])[0][0], "n.d."))'
  venue: 'if(container-title, container-title, if(publisher, publisher, ""))'
  yearsOld: 'if(year, (number(today().format("YYYY")) - number(year)), null)'
summaries:
  total: count()
views:
  - type: table
    name: All References
    order: [formula.authorsShort, formula.pubYear, formula.venue, title, DOI]
    sort:
      - property: formula.pubYear
        direction: DESC
      - property: formula.firstAuthor
        direction: ASC
    groupBy: type
"#;
    fs::write(h.root.path().join("a/Literature.base"), base).unwrap();
    fs::write(
        h.root.path().join("a/folder/smith.md"),
        r#"---
title: Example Article
container-title: Journal of Examples
DOI: 10.1234/example
tags: [literature_note]
author:
  - family: Smith
    given: Alice
  - family: Jones
    given: Bob
issued:
  date-parts: [[2023, 6, 15]]
---
Notes.
"#,
    )
    .unwrap();
    fs::write(
        h.root.path().join("a/folder/jones.md"),
        r#"---
title: Earlier Article
tags: [literature_note]
author:
  - family: Jones
issued:
  date-parts: [[2022]]
---
Notes.
"#,
    )
    .unwrap();
    fs::write(
        h.root.path().join("a/folder/broken.md"),
        "---\ntitle: [broken\n---\n",
    )
    .unwrap();

    let listed = json(h.get("/v1/vaults/a/files", WRITER).await).await;
    assert!(
        listed["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|file| file["path"] == "Literature.base")
    );
    let read = h.get("/v1/vaults/a/files/Literature.base", WRITER).await;
    assert_eq!(
        read.headers()["content-type"],
        "application/yaml; charset=utf-8"
    );
    assert_eq!(body(read).await, base.as_bytes());
    let matches = json(h.get("/v1/vaults/a/search?q=authorsShort", WRITER).await).await;
    assert_eq!(matches["matches"][0]["path"], "Literature.base");

    let invalid = h
        .put(
            "/v1/vaults/a/files/Invalid.base",
            WRITER,
            ("if-none-match", "*"),
            "- not\n- a mapping\n",
        )
        .await;
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
    assert!(!h.root.path().join("a/Invalid.base").exists());
    let valid = h
        .put(
            "/v1/vaults/a/files/Valid.base",
            WRITER,
            ("if-none-match", "*"),
            "views:\n  - name: Test\n",
        )
        .await;
    assert_eq!(valid.status(), StatusCode::CREATED);

    let first = json(
        h.get(
            "/v1/vaults/a/base?path=Literature.base&view=All%20References&limit=1&include_properties=true",
            READER,
        )
        .await,
    )
    .await;
    assert_eq!(first["base"], "Literature.base");
    assert_eq!(first["view"], "All References");
    assert_eq!(first["rows"][0]["path"], "folder/smith.md");
    assert_eq!(
        first["rows"][0]["values"]["formula.authorsShort"],
        "Smith et al."
    );
    assert_eq!(first["rows"][0]["values"]["formula.pubYear"], 2023.0);
    assert_eq!(
        first["rows"][0]["values"]["formula.venue"],
        "Journal of Examples"
    );
    assert_eq!(first["rows"][0]["properties"]["DOI"], "10.1234/example");
    assert_eq!(first["skipped"]["count"], 1);
    assert_eq!(
        first["skipped"]["paths"],
        serde_json::json!(["folder/broken.md"])
    );
    assert_eq!(first["index"]["state"], "scan");
    assert!(
        first["unsupported"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("groupBy"))
    );
    assert!(
        first["unsupported"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("summaries"))
    );
    assert!(
        first["unsupported"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("function:today"))
    );
    assert!(
        first["unsupported"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("method:format"))
    );
    let cursor = first["next_cursor"].as_str().unwrap();
    let second = json(
        h.get(
            &format!("/v1/vaults/a/base?path=Literature.base&view=All%20References&limit=1&cursor={cursor}"),
            READER,
        )
        .await,
    )
    .await;
    assert_eq!(second["rows"][0]["path"], "folder/jones.md");
    assert!(second["next_cursor"].is_null());
    assert!(second["rows"][0].get("properties").is_none());
    for uri in [
        "/v1/vaults/a/base?path=note.md",
        "/v1/vaults/a/base?path=Literature.base&limit=0",
        "/v1/vaults/a/base?path=Literature.base&limit=501",
        "/v1/vaults/a/base?path=Literature.base&view=Missing",
        "/v1/vaults/a/base?path=Literature.base&cursor=not-hex",
        "/v1/vaults/a/base?path=Literature.base&extra=true",
    ] {
        assert_eq!(
            h.get(uri, READER).await.status(),
            StatusCode::BAD_REQUEST,
            "{uri}"
        );
    }

    fs::create_dir(h.root.path().join("a/large")).unwrap();
    let large_value = "x".repeat(60_000);
    for index in 0..36 {
        fs::write(
            h.root.path().join(format!("a/large/{index}.md")),
            format!("---\nblob: '{large_value}'\n---\n"),
        )
        .unwrap();
    }
    fs::write(
        h.root.path().join("a/Large.base"),
        "filters: \"file.inFolder('large')\"\nviews:\n  - name: All\n    order: [blob]\n",
    )
    .unwrap();
    assert_eq!(
        h.get("/v1/vaults/a/base?path=Large.base", READER)
            .await
            .status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );

    assert_eq!(
        h.get("/v1/vaults/b/base?path=Literature.base", WRITER)
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn status_reports_local_availability_and_unknown_sync() {
    let h = Harness::new();
    let value = json(h.get("/v1/vaults/a/status", WRITER).await).await;
    assert_eq!(value["vault_id"], "a");
    assert_eq!(value["access"], "read-write");
    assert_eq!(value["local_available"], true);
    assert_eq!(value["sync"], "unknown");
    assert_eq!(
        h.get("/v1/vaults/b/status", WRITER).await.status(),
        StatusCode::NOT_FOUND
    );
    let value = json(h.get("/v1/vaults/b/status", OTHER).await).await;
    assert_eq!(value["access"], "read-write");
}

// --- agent minting (shared lilco surface) ----------------------------------

const MANAGER: &str = "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";
const PLAIN: &str = "1111111111111111111111111111111111111111111111111111111111111111";

struct KeysHarness {
    app: Router,
    keys: tempfile::TempDir,
    // Held only so the vault temp dir outlives the service.
    _root: tempfile::TempDir,
}

impl KeysHarness {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("v")).unwrap();
        let keys = tempfile::tempdir().unwrap();
        fs::write(keys.path().join("manager.token"), MANAGER).unwrap();
        fs::write(
            keys.path().join("manager.permissions"),
            "v:read-write\nauth:manage\n",
        )
        .unwrap();
        fs::write(keys.path().join("plain.token"), PLAIN).unwrap();
        fs::write(keys.path().join("plain.permissions"), "v:read\n").unwrap();
        let text = format!(
            r#"
[auth]
keys_dir = "{}"
[[vaults]]
id = "v"
path = "{}"
"#,
            keys.path().display(),
            root.path().join("v").display()
        );
        let service = Service::from_config(Config::parse(&text).unwrap(), |_| None).unwrap();
        Self {
            app: http::router(Arc::new(service)),
            keys,
            _root: root,
        }
    }

    async fn request(&self, method: &str, uri: &str, token: &str, body: &str) -> Response {
        self.app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_owned()))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    async fn json_request(&self, method: &str, uri: &str, token: &str, body: &str) -> Value {
        json(self.request(method, uri, token, body).await).await
    }
}

#[tokio::test]
async fn agent_minting_round_trip() {
    let h = KeysHarness::new();

    // Only auth:manage may mint.
    let r = h
        .request(
            "POST",
            "/v1/auth/agents",
            PLAIN,
            r#"{"name":"newbie","permissions":["v:read"]}"#,
        )
        .await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    assert_eq!(json(r).await["error"]["code"], "auth_manager_required");

    // Invalid permissions are rejected.
    let r = h
        .request(
            "POST",
            "/v1/auth/agents",
            MANAGER,
            r#"{"name":"newbie","permissions":["nope:read"]}"#,
        )
        .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);

    // Mint: 64-hex token in the response, persisted as the keys-dir pair.
    let r = h
        .request(
            "POST",
            "/v1/auth/agents",
            MANAGER,
            r#"{"name":"newbie","permissions":["v:read"]}"#,
        )
        .await;
    assert_eq!(r.status(), StatusCode::CREATED);
    let value = json(r).await;
    let token = value["token"].as_str().unwrap().to_owned();
    assert_eq!(token.len(), 64);
    assert!(token.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_eq!(
        fs::read_to_string(h.keys.path().join("newbie.token")).unwrap(),
        token
    );
    assert_eq!(
        fs::read_to_string(h.keys.path().join("newbie.permissions")).unwrap(),
        "v:read\n"
    );

    // The minted token authenticates.
    let r = h.request("GET", "/v1/vaults", &token, "").await;
    assert_eq!(r.status(), StatusCode::OK);

    // Re-minting the same name rotates: the old token stops working.
    let rotated = h
        .json_request(
            "POST",
            "/v1/auth/agents",
            MANAGER,
            r#"{"name":"newbie","permissions":["v:read"]}"#,
        )
        .await["token"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(rotated, token);
    let r = h.request("GET", "/v1/vaults", &token, "").await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

    // Listing shows names and permissions but never tokens.
    let raw = body(h.request("GET", "/v1/auth/agents", MANAGER, "").await).await;
    let text = String::from_utf8(raw.clone()).unwrap();
    assert!(!text.contains(&rotated));
    let value: Value = serde_json::from_slice(&raw).unwrap();
    let names: Vec<&str> = value["agents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|agent| agent["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["manager", "newbie", "plain"]);

    // Self-revocation is refused.
    let r = h
        .request("DELETE", "/v1/auth/agents/manager", MANAGER, "")
        .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);

    // Revoke: files gone, token dead, second revoke is a 404.
    let r = h
        .request("DELETE", "/v1/auth/agents/newbie", MANAGER, "")
        .await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    assert!(!h.keys.path().join("newbie.token").exists());
    let r = h.request("GET", "/v1/vaults", &rotated, "").await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    let r = h
        .request("DELETE", "/v1/auth/agents/newbie", MANAGER, "")
        .await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn managers_can_list_grantable_vaults_without_data_access() {
    let h = Harness::new();
    let r = h.get("/v1/auth/vaults", ADMIN).await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(json(r).await["vaults"], serde_json::json!(["a", "b"]));
    assert_eq!(
        json(h.get("/v1/vaults", ADMIN).await).await["vaults"],
        serde_json::json!([])
    );
    let r = h.get("/v1/auth/vaults", READER).await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    let r = h
        .request("GET", "/v1/auth/vaults", None, &[], Body::empty())
        .await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn minting_requires_a_keys_directory() {
    let h = Harness::new();
    let r = h
        .request(
            "POST",
            "/v1/auth/agents",
            Some(ADMIN),
            &[("content-type", "application/json")],
            r#"{"name":"x","permissions":["a:read"]}"#,
        )
        .await;
    assert_eq!(r.status(), StatusCode::CONFLICT);
    assert_eq!(json(r).await["error"]["code"], "keys_dir_required");
    // Listing still works without a key directory.
    let r = h
        .request("GET", "/v1/auth/agents", Some(ADMIN), &[], Body::empty())
        .await;
    assert_eq!(r.status(), StatusCode::OK);
}
