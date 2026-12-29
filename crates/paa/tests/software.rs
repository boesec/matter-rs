//! The software versions of the ledger and the download of a file, against a local HTTP
//! server that stands in for the ledger and for a vendor's file server.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use matter_rs_paa::Ledger;
use matter_rs_paa::software::SoftwareLedger;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// What the server answers for a path.
#[derive(Clone)]
enum Answer {
    /// A status and a body, with its length announced.
    Body(u16, Vec<u8>),
    /// A body without an announced length, ended by closing the connection.
    Unannounced(Vec<u8>),
    /// A redirect to this address.
    Redirect(String),
}

type Routes = Arc<Mutex<HashMap<String, Answer>>>;

/// A local HTTP/1.1 server with fixed answers.
struct Server {
    url: String,
    routes: Routes,
    hits: Arc<Mutex<Vec<String>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Server {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let routes: Routes = Arc::default();
        let hits: Arc<Mutex<Vec<String>>> = Arc::default();
        let (task_routes, task_hits) = (routes.clone(), hits.clone());
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let (routes, hits) = (task_routes.clone(), task_hits.clone());
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buffer = [0u8; 1024];
                    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                        match stream.read(&mut buffer).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => request.extend_from_slice(&buffer[..n]),
                        }
                    }
                    let request = String::from_utf8_lossy(&request);
                    let path = request.split(' ').nth(1).unwrap_or_default().to_owned();
                    hits.lock().unwrap().push(path.clone());
                    let answer = routes
                        .lock()
                        .unwrap()
                        .get(&path)
                        .cloned()
                        .unwrap_or(Answer::Body(404, b"{}".to_vec()));
                    let (head, body) = match answer {
                        Answer::Body(status, body) => (
                            format!(
                                "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                                body.len()
                            ),
                            body,
                        ),
                        Answer::Unannounced(body) => (
                            String::from("HTTP/1.1 200 X\r\nconnection: close\r\n\r\n"),
                            body,
                        ),
                        Answer::Redirect(to) => (
                            format!(
                                "HTTP/1.1 302 X\r\nlocation: {to}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                            ),
                            Vec::new(),
                        ),
                    };
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(&body).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        Self {
            url,
            routes,
            hits,
            task,
        }
    }

    fn ledger(&self) -> Ledger {
        Ledger::at("stand-in", &self.url)
    }

    fn answer(&self, path: &str, answer: Answer) {
        self.routes.lock().unwrap().insert(path.to_owned(), answer);
    }

    fn json(&self, path: &str, body: &str) {
        self.answer(path, Answer::Body(200, body.as_bytes().to_vec()));
    }

    fn hits(&self) -> Vec<String> {
        self.hits.lock().unwrap().clone()
    }

    async fn stop(self) {
        self.task.abort();
        let _ = self.task.await;
    }
}

/// Fetches `url` into memory; the bytes, or why not, with what had arrived by then.
async fn fetch(
    software: &SoftwareLedger,
    ledger: &Ledger,
    url: &str,
    max: u64,
) -> (Result<u64, String>, Vec<u8>) {
    let mut file = Vec::new();
    let result = software
        .download(ledger, url, max, &mut |piece: &[u8]| {
            file.extend_from_slice(piece);
            Ok(())
        })
        .await;
    (result, file)
}

#[tokio::test]
async fn versions_and_records_are_asked_for_by_product() {
    let server = Server::start().await;
    let ledger = server.ledger();
    let software = SoftwareLedger::new(vec![ledger.clone()]);
    assert_eq!(software.ledgers(), std::slice::from_ref(&ledger));
    server.json(
        "/dcl/model/versions/4874/80",
        r#"{"modelVersions":{"vid":4874,"pid":80,"softwareVersions":[6200,9082]}}"#,
    );
    server.json(
        "/dcl/model/versions/4874/80/9082",
        r#"{"modelVersion":{"vid":4874,"pid":80,"softwareVersion":9082,
            "softwareVersionString":"3.5.0","softwareVersionValid":true,
            "otaUrl":"https://example.org/a.ota","otaFileSize":"12"}}"#,
    );

    assert_eq!(
        software.versions(&ledger, 4874, 80).await.unwrap(),
        Some(vec![6200, 9082])
    );
    let record = software
        .version(&ledger, 4874, 80, 9082)
        .await
        .unwrap()
        .expect("the ledger has the version");
    assert_eq!(record.version_string.as_deref(), Some("3.5.0"));
    assert_eq!(record.ota_file_size, Some(12));

    // A product, and a version, nobody entered: no entry, which is not a failure.
    assert_eq!(software.versions(&ledger, 4874, 81).await.unwrap(), None);
    assert_eq!(software.version(&ledger, 4874, 80, 7).await.unwrap(), None);
    assert_eq!(
        server.hits(),
        [
            "/dcl/model/versions/4874/80",
            "/dcl/model/versions/4874/80/9082",
            "/dcl/model/versions/4874/81",
            "/dcl/model/versions/4874/80/7",
        ]
    );
    server.stop().await;
}

#[tokio::test]
async fn a_ledger_that_fails_is_an_error_and_not_an_empty_answer() {
    let server = Server::start().await;
    let ledger = server.ledger();
    let software = SoftwareLedger::new(vec![ledger.clone()]);
    server.answer(
        "/dcl/model/versions/1/2",
        Answer::Body(503, b"busy".to_vec()),
    );
    server.json("/dcl/model/versions/1/3", "<html>");
    server.answer(
        "/dcl/model/versions/1/4",
        Answer::Body(200, vec![b' '; 300 * 1024]),
    );
    let error = software.versions(&ledger, 1, 2).await.unwrap_err();
    assert!(error.contains("503"), "{error}");
    let error = software.versions(&ledger, 1, 3).await.unwrap_err();
    assert!(error.contains("not readable"), "{error}");
    let error = software.versions(&ledger, 1, 4).await.unwrap_err();
    assert!(error.contains("more than"), "{error}");

    // Nobody listens any more.
    server.stop().await;
    assert!(software.versions(&ledger, 1, 2).await.is_err());
    assert!(software.version(&ledger, 1, 2, 3).await.is_err());
}

#[tokio::test]
async fn a_file_is_fetched_piece_by_piece_up_to_the_limit() {
    let server = Server::start().await;
    let ledger = server.ledger();
    let software = SoftwareLedger::new(vec![ledger.clone()]);
    let image: Vec<u8> = (0..200_000_u32).map(|i| (i % 251) as u8).collect();
    server.answer("/files/a.ota", Answer::Body(200, image.clone()));
    server.answer("/files/b.ota", Answer::Unannounced(image.clone()));
    let url = |name: &str| format!("{}/files/{name}", server.url);

    let (result, file) = fetch(&software, &ledger, &url("a.ota"), 200_000).await;
    assert_eq!(result, Ok(200_000));
    assert_eq!(file, image);

    // Too large by its announced length: nothing is fetched.
    let (result, file) = fetch(&software, &ledger, &url("a.ota"), 199_999).await;
    assert!(result.unwrap_err().contains("more than the limit"));
    assert!(file.is_empty());

    // Too large without an announced length: given up when the limit is passed.
    let (result, file) = fetch(&software, &ledger, &url("b.ota"), 50_000).await;
    assert!(result.unwrap_err().contains("larger than the limit"));
    assert!(file.len() <= 50_000);
    let (result, file) = fetch(&software, &ledger, &url("b.ota"), 200_000).await;
    assert_eq!(result, Ok(200_000));
    assert_eq!(file, image);

    // A file that is not there, and a sink that cannot write.
    let (result, _) = fetch(&software, &ledger, &url("none.ota"), 10).await;
    assert!(result.unwrap_err().contains("404"));
    let result = software
        .download(&ledger, &url("a.ota"), 200_000, &mut |_: &[u8]| {
            Err(std::io::Error::other("the disk is full"))
        })
        .await;
    assert!(result.unwrap_err().contains("the disk is full"));
    server.stop().await;
}

#[tokio::test]
async fn files_are_fetched_over_https_only_unless_the_ledger_is_a_local_stand_in() {
    let server = Server::start().await;
    server.answer("/files/a.ota", Answer::Body(200, b"image".to_vec()));
    let url = format!("{}/files/a.ota", server.url);

    // The stand-in on the loopback interface may name a file there.
    let stand_in = server.ledger();
    assert!(stand_in.is_plain_loopback());
    let software = SoftwareLedger::new(vec![stand_in.clone()]);
    let (result, file) = fetch(&software, &stand_in, &url, 100).await;
    assert_eq!(result, Ok(5));
    assert_eq!(file, b"image");
    let before = server.hits().len();

    // The public ledgers may not: the same address is not even asked.
    for public in [Ledger::mainnet(), Ledger::testnet()] {
        assert!(!public.is_plain_loopback());
        let (result, file) = fetch(&software, &public, &url, 100).await;
        assert!(result.unwrap_err().contains("HTTPS only"));
        assert!(file.is_empty());
    }
    // Neither may the stand-in name a file elsewhere over plain HTTP, or a local file.
    for elsewhere in ["http://192.0.2.1/a.ota", "file:///etc/hostname", "a.ota"] {
        let (result, _) = fetch(&software, &stand_in, elsewhere, 100).await;
        assert!(result.is_err(), "{elsewhere}");
    }
    assert_eq!(server.hits().len(), before);
    server.stop().await;
}

#[tokio::test]
async fn redirects_are_followed_a_few_times_and_never_out_of_the_loopback_interface() {
    let server = Server::start().await;
    let ledger = server.ledger();
    let software = SoftwareLedger::new(vec![ledger.clone()]);
    let url = |name: &str| format!("{}/files/{name}", server.url);
    server.answer("/files/a.ota", Answer::Body(200, b"image".to_vec()));
    server.answer("/files/moved.ota", Answer::Redirect(url("a.ota")));
    server.answer("/files/loop.ota", Answer::Redirect(url("loop.ota")));
    server.answer(
        "/files/away.ota",
        Answer::Redirect(String::from("http://192.0.2.1/a.ota")),
    );
    server.answer(
        "/files/local.ota",
        Answer::Redirect(String::from("file:///etc/hostname")),
    );

    let (result, file) = fetch(&software, &ledger, &url("moved.ota"), 100).await;
    assert_eq!(result, Ok(5));
    assert_eq!(file, b"image");

    let (result, _) = fetch(&software, &ledger, &url("loop.ota"), 100).await;
    assert!(result.is_err());
    // The first request and at most five redirects more, and one over.
    let loops = server
        .hits()
        .iter()
        .filter(|path| *path == "/files/loop.ota")
        .count();
    assert!((2..=7).contains(&loops), "{loops} requests");

    for refused in ["away.ota", "local.ota"] {
        let (result, file) = fetch(&software, &ledger, &url(refused), 100).await;
        assert!(result.is_err(), "{refused}");
        assert!(file.is_empty());
    }
    server.stop().await;
}
