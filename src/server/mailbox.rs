//! The journal, not the notification channel, owns every accepted message.
//! Readers hold a cursor, a wakeup receiver and at most one in-flight record.

use std::{collections::BTreeMap, io, sync::Arc};

use crate::SessionId;
use anyhow::anyhow;
use tokio::io::{AsyncBufRead, AsyncWrite};
use tokio::sync::watch;

use super::{Fault, Outcome, Server, error};
use crate::mail::{Mail, MailBody};
use crate::protocol::{Reply, read_request, write_reply};

#[derive(Default)]
struct Journal {
    records: Vec<Arc<Mail>>,
    changed: watch::Sender<()>,
}

#[derive(Default)]
pub(super) struct Mailboxes(BTreeMap<SessionId, Journal>);

impl Mailboxes {
    pub(super) fn remove(&mut self, session: SessionId) {
        self.0.remove(&session); // dropping the sender wakes idle readers
    }

    pub(super) fn append(&mut self, from: u64, to: u64, body: MailBody) -> u64 {
        let journal = self.0.entry(SessionId(to)).or_default();
        let sequence = journal.records.len() as u64 + 1;
        journal.records.push(Arc::new(Mail {
            sequence,
            from,
            to,
            body,
        }));
        journal.changed.send_replace(());
        sequence
    }

    fn subscribe(&mut self, session: SessionId, after: u64) -> Outcome<watch::Receiver<()>> {
        let journal = self.0.entry(session).or_default();
        if after > journal.records.len() as u64 {
            return Err(Fault::invalid(anyhow!(
                "inbox cursor exceeds recipient's last sequence"
            )));
        }
        Ok(journal.changed.subscribe())
    }
}

impl Server {
    pub(super) async fn send_message(&self, from: u64, to: u64, text: String) -> Outcome<Reply> {
        let _settling = self.settling.lock().await;
        let mut r = self.registry.lock().await;
        r.session(from)?;
        r.session(to)?;
        r.note_activity(SessionId(to))?;
        let sequence = r.mailboxes.append(from, to, MailBody::Text { text });
        Ok(Reply::Sent { sequence })
    }

    async fn next_mail(
        &self,
        session: SessionId,
        cursor: usize,
        changed: &mut watch::Receiver<()>,
    ) -> Option<Arc<Mail>> {
        loop {
            {
                let r = self.registry.lock().await;
                let journal = r.mailboxes.0.get(&session)?;
                if let Some(message) = journal.records.get(cursor) {
                    return Some(message.clone());
                }
                // The empty-tail check and wakeup cut are indivisible wrt append.
                changed.borrow_and_update();
            }
            changed.changed().await.ok()?;
        }
    }

    pub(super) async fn inbox(
        &self,
        session: u64,
        after: u64,
        read: &mut (impl AsyncBufRead + Unpin),
        write: &mut (impl AsyncWrite + Unpin),
    ) -> io::Result<()> {
        let subscription = {
            let mut r = self.registry.lock().await;
            r.session(session)
                .map(|_| ())
                .and_then(|()| r.mailboxes.subscribe(SessionId(session), after))
        };
        let mut changed = match subscription {
            Ok(changed) => changed,
            Err(e) => return write_reply(write, &e.into()).await,
        };
        let mut cursor = after as usize; // validated against the Vec length
        let mut reply = Reply::InboxReady { session, after };
        let peer = async {
            match read_request(read).await {
                Ok(None) => None,
                Ok(Some(_)) => Some(
                    Fault::invalid(anyhow!("close an inbox subscription to stop reading")).into(),
                ),
                Err(e) => Some(error(e.code, e.to_string())),
            }
        };
        tokio::pin!(peer);
        let last = loop {
            {
                let sending = write_reply(write, &reply);
                tokio::pin!(sending);
                tokio::select! {
                    biased;
                    interrupted = &mut peer => {
                        let Some(last) = interrupted else { return Ok(()) };
                        // On protocol error finish this line before writing the error.
                        // EOF instead cancels even a backpressured write immediately.
                        sending.await?;
                        break last;
                    },
                    result = &mut sending => result?,
                }
            }
            tokio::select! {
                biased;
                interrupted = &mut peer => match interrupted {
                    Some(last) => break last,
                    None => return Ok(()),
                },
                next = self.next_mail(SessionId(session), cursor, &mut changed) => match next {
                    Some(message) => {
                        reply = Reply::Delivery { message };
                        cursor += 1;
                    },
                    None => break Reply::InboxClosed { session },
                },
            }
        };
        write_reply(write, &last).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Sessions;
    use crate::protocol::{Request, read_reply};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, duplex};

    #[tokio::test]
    async fn backpressured_inbox_catches_up_and_half_close_cancels_a_partial_delivery() {
        let server = Arc::new(Server::new(
            Default::default(),
            Default::default(),
            Sessions::default(),
        ));
        let Reply::Created { session } = server
            .control(Request::Create {
                name: "reader".into(),
                repo: None,
                adapter: Some("pi".into()),
                tsp: false,
                command: vec![
                    std::env::current_exe()
                        .unwrap()
                        .into_os_string()
                        .into_string()
                        .unwrap(),
                    "--list".into(),
                ],
                cols: 12,
                rows: 4,
            })
            .await
            .unwrap()
        else {
            panic!("expected session")
        };
        let id = session.id;
        let (peer, endpoint) = duplex(64);
        let mut peer = BufReader::new(peer);
        let (r, mut w) = tokio::io::split(endpoint);
        let mut r = BufReader::new(r);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let exercise = async {
                assert!(matches!(
                    read_reply(&mut peer).await.unwrap(),
                    Some(Reply::InboxReady { .. })
                ));
                for n in 1..=300 {
                    server.send_message(id, id, n.to_string()).await.unwrap();
                }
                for n in 1..=300 {
                    let Some(Reply::Delivery { message }) = read_reply(&mut peer).await.unwrap()
                    else {
                        panic!("lost mail {n}")
                    };
                    assert_eq!(message.sequence, n);
                    assert!(
                        matches!(&message.body, MailBody::Text { text } if *text == n.to_string())
                    );
                }
                server.send_message(id, id, "x".repeat(8192)).await.unwrap();
                assert!(!peer.fill_buf().await.unwrap().is_empty());
                // A write is blocked mid-record. Other controls still commit,
                // and even if the peer never drains another byte, EOF releases
                // its subscription. Keep its read half alive through join.
                server
                    .send_message(id, id, "after blocked write".into())
                    .await
                    .unwrap();
                peer.get_mut().shutdown().await.unwrap();
            };
            let (served, ()) = tokio::join!(server.inbox(id, 0, &mut r, &mut w), exercise);
            served.unwrap();
        })
        .await
        .expect("slow inbox consumer pinned a write or the registry");
    }
}
