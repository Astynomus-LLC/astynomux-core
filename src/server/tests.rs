use std::time::Duration;

use super::*;
use crate::protocol::{Input, read_reply};
use tokio::io::{AsyncWriteExt, duplex};

#[tokio::test]
async fn pending_input_and_partial_detach_do_not_block_redraw_resize_or_kill() {
    // The real slave deliberately does not consume input. Use a tiny in-memory
    // peer for deterministic frame fragmentation, not to simulate a child.
    tokio::time::timeout(Duration::from_secs(8), async {
        let server = Arc::new(Server::new(
            PathBuf::new(),
            PathBuf::new(),
            Sessions::default(),
        ));
        let created = server
            .control(Request::Create {
                name: "blocked".into(),
                repo: None,
                adapter: None,
                tsp: false,
                cols: 24,
                rows: 4,
                command: [
                    "/bin/sh",
                    "-c",
                    "stty raw -echo; printf READY; exec sleep 30",
                ]
                .map(String::from)
                .into(),
            })
            .await
            .unwrap();
        let Reply::Created { session } = created else {
            panic!("expected created")
        };
        let id = session.id;
        let (local, peer) = duplex(512);
        let (r, mut w) = tokio::io::split(local);
        let mut r = BufReader::new(r);
        let attachment = server.attach(id, None, false, &mut r, &mut w);
        let exercise = async {
            let (r, mut w) = tokio::io::split(peer);
            let mut r = BufReader::new(r);
            loop {
                let Some(Reply::Frame { frame }) = read_reply(&mut r).await.unwrap() else {
                    panic!("expected grid")
                };
                if frame.screen[0].text() == "READY" {
                    break;
                }
            }
            let input = server.control(Request::Input {
                session: id,
                pane: None,
                input: Input::Bytes {
                    bytes: vec![b'x'; 256 * 1024],
                },
            });
            tokio::pin!(input);
            tokio::select! {
                biased;
                _ = &mut input => panic!("slave should not have consumed 256 KiB"),
                () = std::future::ready(()) => {},
            }
            w.write_all(b"{\"version\":").await.unwrap();
            server
                .control(Request::Resize {
                    session: id,
                    pane: None,
                    cols: 31,
                    rows: 5,
                })
                .await
                .unwrap();
            loop {
                let Some(Reply::Frame { frame }) = read_reply(&mut r).await.unwrap() else {
                    panic!("expected resize")
                };
                if (frame.cols, frame.rows) == (31, 5) {
                    break;
                }
            }
            w.write_all(b"{\"major\":1,\"minor\":0},\"type\":\"detach\"}\n")
                .await
                .unwrap();
            assert!(matches!(
                read_reply(&mut r).await.unwrap(),
                Some(Reply::Detached)
            ));
            server.control(Request::Kill { session: id }).await.unwrap();
            assert!(
                input.await.is_err(),
                "unconsumed write was reported as delivered"
            );
        };
        let (served, ()) = tokio::join!(attachment, exercise);
        served.unwrap();
    })
    .await
    .expect("one blocked peer pinned the registry or a partial line was lost");
}
