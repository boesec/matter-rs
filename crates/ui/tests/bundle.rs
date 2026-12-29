//! The committed bundle: every file of it is embedded and served by the management API with
//! the right media type, the page fits the content security policy it is served with, and the
//! application keeps the management token where it was decided to keep it.

#[path = "../../mgmt-api/tests/common/mod.rs"]
mod common;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use common::{FakeSource, TOKEN, scratch};
use matter_rs_engine::Secret;
use matter_rs_mgmt_api::{CONTENT_SECURITY_POLICY, router_with_site};
use tower::ServiceExt as _;

fn assets() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("assets")
}

fn asset(name: &str) -> Vec<u8> {
    let path = assets().join(name);
    fs::read(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn asset_text(name: &str) -> String {
    String::from_utf8(asset(name)).unwrap_or_else(|_| panic!("{name} is not UTF-8"))
}

/// The path a file of the bundle is served under.
fn served_path(name: &str) -> String {
    if name == "index.html" {
        String::from("/")
    } else {
        format!("/{name}")
    }
}

#[test]
fn every_file_of_the_bundle_is_embedded_and_nothing_else() {
    let on_disk: BTreeSet<String> = fs::read_dir(assets())
        .expect("the assets directory")
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    let embedded: BTreeSet<String> = matter_rs_ui::site()
        .files()
        .iter()
        .map(|file| match file.path {
            "/" => String::from("index.html"),
            path => path.trim_start_matches('/').to_owned(),
        })
        .collect();
    assert_eq!(embedded, on_disk);
    for file in matter_rs_ui::site().files() {
        let name = match file.path {
            "/" => "index.html",
            path => path.trim_start_matches('/'),
        };
        assert_eq!(file.body, asset(name), "{name}");
    }
}

#[tokio::test]
async fn the_management_api_serves_the_bundle() {
    let source = FakeSource::new(&scratch("ui-bundle"));
    let token = Some(Secret::new(String::from(TOKEN)));
    let app = router_with_site(Arc::new(source), token, matter_rs_ui::site());

    for (name, content_type) in [
        ("index.html", "text/html; charset=utf-8"),
        ("style.css", "text/css; charset=utf-8"),
        ("favicon.svg", "image/svg+xml"),
        ("boot.js", "text/javascript; charset=utf-8"),
        ("app.js", "text/javascript; charset=utf-8"),
        ("app_bg.wasm", "application/wasm"),
    ] {
        // As a browser on another machine asks: no token, the server's own name.
        let mut request = Request::builder()
            .uri(served_path(name))
            .header("host", "bridge.example:8080")
            .body(Body::empty())
            .unwrap();
        let peer: std::net::SocketAddr = "192.168.1.20:50000".parse().unwrap();
        request.extensions_mut().insert(ConnectInfo(peer));
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{name}");
        let header = |header: &str| {
            response
                .headers()
                .get(header)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
        };
        assert_eq!(
            header("content-type").as_deref(),
            Some(content_type),
            "{name}"
        );
        assert_eq!(
            header("content-security-policy").as_deref(),
            Some(CONTENT_SECURITY_POLICY),
            "{name}"
        );
        assert_eq!(header("x-content-type-options").as_deref(), Some("nosniff"));
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(body.as_ref(), asset(name), "{name}");
    }
}

#[test]
fn the_page_has_nothing_inline_and_loads_only_its_own_files() {
    let page = asset_text("index.html");
    let lower = page.to_lowercase();
    // No inline script or style, no event handler attribute, nothing from another server: the
    // content security policy would block each of them, and the page must not rely on that.
    assert!(!lower.contains("<style"), "inline style sheet");
    assert!(!lower.contains(" style="), "inline style attribute");
    assert!(!lower.contains("javascript:"), "script URL");
    assert!(
        !lower.contains("http://") && !lower.contains("https://"),
        "foreign URL"
    );
    for (index, _) in lower.match_indices(" on") {
        let attribute: String = lower[index + 1..]
            .chars()
            .take_while(char::is_ascii_alphabetic)
            .collect();
        assert!(
            !lower[index + 1 + attribute.len()..].starts_with('='),
            "event handler attribute {attribute}"
        );
    }
    let scripts: Vec<&str> = lower
        .match_indices("<script")
        .map(|(index, _)| {
            let end = lower[index..].find('>').expect("the tag ends") + index;
            &lower[index..=end]
        })
        .collect();
    assert_eq!(scripts, ["<script type=\"module\" src=\"boot.js\">"]);
    assert!(lower.contains("<script type=\"module\" src=\"boot.js\"></script>"));

    // Every file the page and its start script name is part of the bundle, by a relative
    // address, so that the UI also works behind a proxy that serves it below a path prefix.
    let served: Vec<&str> = matter_rs_ui::site()
        .files()
        .iter()
        .map(|file| file.path)
        .collect();
    for reference in ["favicon.svg", "style.css", "boot.js"] {
        assert!(page.contains(&format!("=\"{reference}\"")), "{reference}");
        assert!(
            served.contains(&format!("/{reference}").as_str()),
            "{reference}"
        );
    }
    let boot = asset_text("boot.js");
    assert!(boot.contains("from \"./app.js\""), "{boot}");
    assert!(served.contains(&"/app.js") && served.contains(&"/app_bg.wasm"));
}

#[test]
fn the_generated_files_are_a_module_and_its_glue() {
    let wasm = asset("app_bg.wasm");
    assert_eq!(&wasm[..8], b"\0asm\x01\0\0\0", "not a WebAssembly module");
    let glue = asset_text("app.js");
    // The glue finds the module next to itself and is an ES module with a default export.
    assert!(
        glue.contains("app_bg.wasm"),
        "the glue does not name the module"
    );
    assert!(
        glue.contains(" as default"),
        "the glue has no default export"
    );
    // The policy has no `'unsafe-eval'`: the glue must not need it.
    for forbidden in ["eval(", "new Function("] {
        assert!(!glue.contains(forbidden), "the glue uses {forbidden}");
    }
    // Built with the paths of the machine mapped away: the bundle names no user and no
    // checkout.
    for needle in [&b"/home/"[..], b"/Users/", b"\\Users\\"] {
        assert!(
            !wasm.windows(needle.len()).any(|window| window == needle),
            "the module contains a path of the machine that built it"
        );
    }
}

#[test]
fn the_pairing_code_of_a_device_is_masked_and_kept_nowhere() {
    let sources = application_sources();
    let page = &sources
        .iter()
        .find(|(path, _)| path.ends_with("pages/controller.rs"))
        .expect("the controller page")
        .1;
    let field = page
        .split("<input")
        .find(|tag| tag.contains("id=\"device-code\""))
        .expect("the field of the code");
    let field = &field[..field.find("/>").expect("the tag ends")];
    assert!(field.contains("type=\"password\""), "{field}");
    assert!(field.contains("autocomplete=\"off\""), "{field}");
    // Read once, when it is sent, and emptied with the next statement: no signal follows it.
    assert!(
        !field.contains("on:") && !field.contains("prop:"),
        "{field}"
    );
    assert_eq!(page.matches("code.value()").count(), 1);
    let read = page.find("code.value()").expect("the field is read");
    let rest = page[read..].split(';').nth(1).expect("a next statement");
    assert_eq!(rest.trim(), "code.set_value(\"\")");
    // The code is made into a request there and nowhere else, and the address and the
    // storage are not written by any page.
    for (path, text) in &sources {
        let is_page = path.ends_with("pages/controller.rs");
        assert_eq!(text.contains("DeviceCode"), is_page, "{}", path.display());
        for forbidden in [
            "set_hash",
            "set_href",
            "push_state",
            "replace_state",
            "history(",
        ] {
            assert!(!text.contains(forbidden), "{}: {forbidden}", path.display());
        }
        if !path.ends_with("session.rs") {
            assert!(!text.contains("storage"), "{}", path.display());
        }
    }
}

#[test]
fn network_credentials_are_masked_and_emptied_when_they_are_read() {
    let sources = application_sources();
    let page = |name: &str| -> &str {
        &sources
            .iter()
            .find(|(path, _)| path.ends_with(name))
            .expect("the page")
            .1
    };
    for (name, id) in [
        ("pages/controller.rs", "wifi-password"),
        ("pages/radios.rs", "thread-dataset"),
    ] {
        let field = page(name)
            .split("<input")
            .find(|tag| tag.contains(&format!("id=\"{id}\"")))
            .expect("the field");
        let field = &field[..field.find("/>").expect("the tag ends")];
        assert!(field.contains("type=\"password\""), "{field}");
        assert!(field.contains("autocomplete=\"off\""), "{field}");
        // No signal follows what is typed.
        assert!(
            !field.contains("on:") && !field.contains("prop:"),
            "{field}"
        );
    }
    // They are read by the one function that empties the field with the same call.
    assert!(page("pages/radios.rs").contains("take(dataset).as_deref().and_then(Dataset::new)"));
    assert!(page("pages/controller.rs").contains("(take(self.ssid), take(self.password))"));
    let take = page("pages/radios.rs")
        .split("fn take(")
        .nth(1)
        .expect("the function");
    let read = take.find("field.value()").expect("the field is read");
    let next = take[read..].split(';').nth(1).expect("a next statement");
    assert_eq!(next.trim(), "field.set_value(\"\")");
    // The command with the address for lending a radio lives in one signal of the component
    // that draws it.
    for (path, text) in &sources {
        let count = text.matches("Lending::default()").count();
        let expected = usize::from(path.ends_with("pages/radios.rs"));
        assert_eq!(count, expected, "{}", path.display());
    }
}

#[test]
fn the_code_of_a_window_is_drawn_and_goes_nowhere_else() {
    let sources = application_sources();
    let files_with = |needle: &str| -> Vec<String> {
        sources
            .iter()
            .filter(|(_, text)| text.contains(needle))
            .map(|(path, _)| {
                let parent = path.parent().and_then(Path::file_name).unwrap_or_default();
                let name = path.file_name().unwrap_or_default();
                format!("{}/{}", parent.to_string_lossy(), name.to_string_lossy())
            })
            .collect()
    };
    // One place asks for a window, and what it gets lives in one signal of that component,
    // which is dropped with it.
    assert_eq!(files_with("open_window("), ["pages/sharing.rs"]);
    assert_eq!(files_with("Window::default()"), ["pages/sharing.rs"]);
    let page = &sources
        .iter()
        .find(|(path, _)| path.ends_with("pages/sharing.rs"))
        .expect("the page")
        .1;
    assert_eq!(
        page.matches("let window = RwSignal::new(Window::default());")
            .count(),
        1
    );
    for elsewhere in ["provide_context", "ArcRwSignal", "thread_local", "static "] {
        assert!(!page.contains(elsewhere), "{elsewhere}");
    }
    // The digits and the payload of a code are read where they are drawn, and nowhere else.
    for part in [".manual_code", ".qr_payload"] {
        assert_eq!(files_with(part), ["pages/mod.rs"], "{part}");
    }
    let drawing = &sources
        .iter()
        .find(|(path, _)| path.ends_with("pages/mod.rs"))
        .expect("the shared parts of the pages")
        .1;
    let start = drawing.find("fn code_view(").expect("the drawing");
    for part in [".manual_code", ".qr_payload"] {
        assert_eq!(
            drawing.find(part),
            drawing[start..].find(part).map(|at| at + start)
        );
    }
    // No way out of the page: storage, address, title, clipboard, console.
    for (path, text) in &sources {
        for forbidden in [
            "local_storage",
            "indexed_db",
            "cookie",
            "set_hash",
            "set_href",
            "set_search",
            "push_state",
            "replace_state",
            "history(",
            "set_title",
            "set_name",
            "clipboard",
            "console",
            "leptos::logging",
            "log!",
            "dbg!",
        ] {
            assert!(!text.contains(forbidden), "{}: {forbidden}", path.display());
        }
        if !path.ends_with("session.rs") {
            assert!(!text.contains("storage"), "{}", path.display());
        }
    }
}

#[test]
fn a_link_out_of_the_page_is_checked_and_tells_the_other_side_nothing() {
    // The only addresses that come from outside are those of release notes. They are drawn in
    // one place, from what `web_link` lets through, and opened without a way back.
    let mut outside = 0;
    for (path, text) in &application_sources() {
        for link in text.split("href=").skip(1) {
            if link.starts_with("target.fragment()") {
                continue;
            }
            outside += 1;
            assert!(path.ends_with("pages/updates.rs"), "{}", path.display());
            assert!(
                link.starts_with("link.to_owned() target=\"_blank\" rel=\"noopener noreferrer\""),
                "{link}"
            );
            assert!(text.contains("match words::web_link(address) {\n        Some(link) =>"));
        }
        for forbidden in ["window().open", "open_with_url"] {
            assert!(!text.contains(forbidden), "{}: {forbidden}", path.display());
        }
    }
    assert_eq!(outside, 1);
}

#[test]
fn text_is_never_drawn_as_markup() {
    for (path, text) in &application_sources() {
        for forbidden in ["inner_html", "set_inner", "outer_html", "insert_adjacent"] {
            assert!(!text.contains(forbidden), "{}: {forbidden}", path.display());
        }
    }
}

/// The code of every Rust source file of the browser application, without its comments.
fn application_sources() -> Vec<(PathBuf, String)> {
    fn walk(directory: &Path, found: &mut Vec<(PathBuf, String)>) {
        for entry in fs::read_dir(directory).expect("a source directory") {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, found);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                // The code only: what a comment says is not what the application does.
                let text: String = fs::read_to_string(&path)
                    .expect("a source file")
                    .lines()
                    .filter(|line| !line.trim_start().starts_with("//"))
                    .map(|line| format!("{line}\n"))
                    .collect();
                found.push((path, text));
            }
        }
    }
    let mut found = Vec::new();
    walk(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../ui-app/src"),
        &mut found,
    );
    assert!(found.len() >= 4, "the application's sources were not found");
    found
}

#[test]
fn the_token_is_kept_in_the_session_storage_and_never_logged() {
    let sources = application_sources();
    // The token is exposed in one module only: the session, which keeps it in the session
    // storage. (The `Authorization` header is written by `matter-rs-ui-core`.)
    let exposing: Vec<String> = sources
        .iter()
        .filter(|(_, text)| text.contains(".expose()"))
        .map(|(path, _)| path.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(exposing, ["session.rs"]);
    let session = &sources
        .iter()
        .find(|(path, _)| path.ends_with("session.rs"))
        .expect("the session module")
        .1;
    assert!(session.contains(".session_storage()"));

    // Nowhere else: no storage that outlives the tab, no cookie, and nothing that writes to
    // the browser's console or any other log.
    for (path, text) in &sources {
        for forbidden in [
            "local_storage",
            "cookie",
            "console",
            "log::",
            "println!",
            "dbg!",
            "leptos::logging",
            "alert",
        ] {
            assert!(
                !text.replace("eprintln!", "").contains(forbidden),
                "{} uses {forbidden}",
                path.display()
            );
        }
        // The only output is the hint of a host build, which has no token.
        if text.contains("eprintln!") {
            assert!(
                path.ends_with("main.rs"),
                "{} writes to stderr",
                path.display()
            );
        }
    }
}
