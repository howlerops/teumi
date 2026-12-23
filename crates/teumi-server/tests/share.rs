//! `/share <file>` against a stand-in for the bridge.

mod common;

use common::{spawn_server_with, WsClient};
use std::io::{Read as _, Write as _};
use teumi_protocol::Payload;

/// Answers every publish with page `page-1`, and hands the bodies over.
fn bridge() -> (String, std::sync::mpsc::Receiver<serde_json::Value>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("ws://{}", listener.local_addr().unwrap());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let (mut got, mut buffer) = (Vec::new(), [0u8; 4096]);
            let body = loop {
                let read = stream.read(&mut buffer).unwrap();
                got.extend_from_slice(&buffer[..read]);
                let text = String::from_utf8_lossy(&got).into_owned();
                if let Some((_, body)) = text.split_once("\r\n\r\n") {
                    if let Ok(value) = serde_json::from_str(body) {
                        break value;
                    }
                }
            };
            let answer = r#"{"id":"page-1","html":true}"#;
            let head = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close";
            write!(
                stream,
                "{head}\r\ncontent-length: {}\r\n\r\n{answer}",
                answer.len()
            )
            .unwrap();
            let _ = tx.send(body);
        }
    });
    (base, rx)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_of_the_project_becomes_a_page_and_keeps_its_address() {
    std::env::set_var("TEUMI_PUBLISH_TOKEN", "token");
    let (base, bodies) = bridge();
    let server = spawn_server_with(vec![], 0, |options| options.bridge_base = Some(base)).await;
    let dir = server.dir.path();
    std::fs::write(
        dir.join("a.html"),
        "<title>Mine</title><script src=x.js></script>",
    )
    .unwrap();
    std::fs::write(dir.join("b.md"), "# Notes\n\nsome *words*").unwrap();
    std::fs::write(dir.join("c.rs"), "fn main() {}").unwrap();
    let mut client = WsClient::connect(server.addr).await;
    client.send(Payload::NewSession { title: None }).await;
    let session_id = client
        .recv_until(|p| matches!(p, Payload::Note { .. }))
        .await
        .session
        .unwrap();
    let mut share = async |path: &str| {
        client
            .send(Payload::ShareFile {
                session_id,
                path: path.into(),
            })
            .await;
        client
            .recv_until(|p| matches!(p, Payload::PagePublished { .. } | Payload::Error { .. }))
            .await
            .payload
    };
    let Payload::PagePublished { url, note } = share("a.html").await else {
        panic!("not published")
    };
    assert!(url.ends_with("/p/page-1") && note.unwrap().contains("`x.js`"));
    let sent = bodies.recv().unwrap();
    assert_eq!(sent["title"], "Mine");
    assert!(sent["id"].is_null());
    share("./a.html").await;
    assert_eq!(bodies.recv().unwrap()["id"], "page-1");

    share("b.md").await;
    let sent = bodies.recv().unwrap();
    assert_eq!(sent["title"], "Notes");
    assert!(sent["content_html"]
        .as_str()
        .unwrap()
        .contains("<em>words</em>"));

    for refused in ["c.rs", "../b.md", "none.html"] {
        assert!(
            matches!(share(refused).await, Payload::Error { .. }),
            "{refused}"
        );
    }
}
