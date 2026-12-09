//! Self-contained wire tests: only loopback sockets and temporary files, no user DB.
use super::*;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::thread;
use std::time::Duration;

type Step = (&'static str, &'static str);

async fn next_transfer_event(
    rx: &mut std::sync::mpsc::Receiver<UiEvent>,
    finished: bool,
) -> UiEvent {
    tokio::time::timeout(Duration::from_secs(2), async move {
        loop {
            while let Ok(event) = rx.try_recv() {
                if matches!(event, UiEvent::TransferFinished { .. })
                    || (!finished && matches!(event, UiEvent::TransferProgress { .. }))
                {
                    return event;
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("transfer must respond without waiting for server timeout")
}

#[tokio::test]
async fn cancelling_active_download_closes_connection_and_next_task_reconnects() {
    let server = Server::start_sessions(vec![
        vec![
            ("USER test", "331 Password\r\n"),
            ("PASS secret", "230 Logged in\r\n"),
            ("TYPE I", "200 Binary\r\n"),
            ("SIZE /slow", "213 100\r\n"),
            ("PASV", ""),
            ("RETR /slow", "STALL:partial"),
        ],
        vec![
            ("USER test", "331 Password\r\n"),
            ("PASS secret", "230 Logged in\r\n"),
            ("TYPE I", "200 Binary\r\n"),
            ("SIZE /next", "213 5\r\n"),
            ("PASV", ""),
            ("RETR /next", "DATA:hello"),
        ],
    ]);
    let id = 1_000_000 + u64::from(server.port);
    let root = std::env::temp_dir().join(format!("cancel-transfer-{}-{id}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let (tx, rx) = unbounded_channel();
    let (events, mut received) = std::sync::mpsc::channel();
    let worker = tokio::spawn(run_transfers(rx, events, server.site(), None));
    for (task_id, name) in [(id, "slow"), (id + 100_000, "next")] {
        tx.send(TransferTask {
            id: task_id,
            direction: crate::bus::Direction::Download,
            remote_path: format!("/{name}"),
            local_path: root.join(name),
            is_dir: false,
        })
        .unwrap();
    }
    let test_worker = tokio::spawn(async move {
        assert!(
            matches!(next_transfer_event(&mut received, false).await, UiEvent::TransferProgress { id: task_id, .. } if task_id == id)
        );
        mark_cancelled(id);
        match next_transfer_event(&mut received, true).await {
            UiEvent::TransferFinished {
                id: task_id,
                ok,
                error,
            } => {
                assert_eq!(task_id, id);
                assert!(!ok);
                assert!(error.unwrap().contains("取消"));
            }
            event => panic!("{event:?}"),
        }
        assert!(
            matches!(next_transfer_event(&mut received, true).await, UiEvent::TransferFinished { id: task_id, ok: true, .. } if task_id == id + 100_000)
        );
        assert!(!take_cancelled(id));
    });
    let outcome = test_worker.await;
    worker.abort();
    let _ = worker.await;
    drop(tx);
    if outcome.is_ok() {
        assert_eq!(std::fs::read(root.join("next")).unwrap(), b"hello");
        assert_eq!(std::fs::read(root.join("slow")).unwrap(), b"partial");
    }
    std::fs::remove_dir_all(root).unwrap();
    outcome.unwrap();
    server.finish();
}

struct Server {
    port: u16,
    worker: thread::JoinHandle<()>,
    commands: std::sync::mpsc::Receiver<String>,
}

impl Server {
    fn start(steps: Vec<Step>) -> Self {
        Self::start_sessions(vec![steps])
    }

    fn start_sessions(sessions: Vec<Vec<Step>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let (commands_tx, commands) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || {
            for steps in sessions {
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                let mut stream = loop {
                    match listener.accept() {
                        Ok((s, _)) => break s,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(
                                std::time::Instant::now() < deadline,
                                "client did not connect"
                            );
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(e) => panic!("accept: {e}"),
                    }
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                stream.set_nodelay(true).unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                stream.write_all(b"220 Regression fixture\r\n").unwrap();
                let mut data_listener = None;
                for (expected, response) in steps {
                    let mut command = String::new();
                    reader.read_line(&mut command).unwrap();
                    assert_eq!(command.trim_end_matches(['\r', '\n']), expected);
                    let _ = commands_tx.send(expected.to_owned());
                    if response == "WAIT" {
                        let mut command = String::new();
                        assert_eq!(reader.read_line(&mut command).unwrap(), 0);
                        break;
                    }
                    if expected == "PASV" {
                        let data = TcpListener::bind("127.0.0.1:0").unwrap();
                        let port = data.local_addr().unwrap().port();
                        write!(
                            stream,
                            "227 Passive (127,0,0,1,{},{})\r\n",
                            port / 256,
                            port % 256
                        )
                        .unwrap();
                        data_listener = Some(data);
                    } else if response.starts_with("DATA:") || response.starts_with("STALL:") {
                        let (mode, body) = response.split_once(':').unwrap();
                        stream.write_all(b"150 Sending data\r\n").unwrap();
                        let listener = data_listener.take().unwrap();
                        listener.set_nonblocking(true).unwrap();
                        let deadline = std::time::Instant::now() + Duration::from_secs(3);
                        let mut data = loop {
                            match listener.accept() {
                                Ok((s, _)) => break s,
                                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                    assert!(
                                        std::time::Instant::now() < deadline,
                                        "missing data connection"
                                    );
                                    thread::sleep(Duration::from_millis(5));
                                }
                                Err(e) => panic!("data accept: {e}"),
                            }
                        };
                        data.set_nonblocking(false).unwrap();
                        data.write_all(body.as_bytes()).unwrap();
                        if mode == "STALL" {
                            let mut command = String::new();
                            assert_eq!(
                                reader.read_line(&mut command).unwrap(),
                                0,
                                "cancel must close transfer connection"
                            );
                            break;
                        }
                        drop(data);
                        stream.write_all(b"226 Done\r\n").unwrap();
                    } else {
                        stream.write_all(response.as_bytes()).unwrap();
                    }
                }
            }
        });
        Self {
            port,
            worker,
            commands,
        }
    }

    fn site(&self) -> Site {
        Site {
            id: 0,
            group_id: None,
            name: "fixture".into(),
            host: "127.0.0.1".into(),
            port: self.port,
            protocol: "ftp".into(),
            username: Some("test".into()),
            password: Some("secret".into()),
            account: None,
            encoding: "auto".into(),
            passive_mode: true,
            login_cmds: None,
            proxy_id: None,
            tls_accept_invalid: false,
            local_path: None,
            remote_path: None,
            notes: String::new(),
            login_type: "normal".into(),
            timezone_offset_minutes: None,
        }
    }

    fn finish(self) {
        self.worker.join().unwrap();
    }
}

#[tokio::test]
async fn acct_after_password_challenge() {
    let server = Server::start(vec![
        ("USER test", "331 Password\r\n"),
        ("PASS secret", "332 Account required\r\n"),
        ("ACCT billing", "230 Logged in\r\n"),
        ("TYPE I", "200 Binary\r\n"),
    ]);
    let mut site = server.site();
    site.account = Some("billing".into());
    let result = FtpConn::open(&site, None).await;
    assert!(result.is_ok(), "{:?}", result.err());
    server.finish();
}

#[tokio::test]
async fn acct_after_username_challenge() {
    let server = Server::start(vec![
        ("USER test", "332 Account required\r\n"),
        ("ACCT billing", "230 Logged in\r\n"),
        ("TYPE I", "200 Binary\r\n"),
    ]);
    let mut site = server.site();
    site.account = Some("billing".into());
    let result = FtpConn::open(&site, None).await;
    assert!(result.is_ok(), "{:?}", result.err());
    server.finish();
}

#[tokio::test]
async fn configured_acct_after_successful_login() {
    let server = Server::start(vec![
        ("USER test", "331 Password\r\n"),
        ("PASS secret", "230 Logged in\r\n"),
        ("ACCT billing", "202 Account unnecessary\r\n"),
        ("TYPE I", "200 Binary\r\n"),
    ]);
    let mut site = server.site();
    site.account = Some("billing".into());
    let result = FtpConn::open(&site, None).await;
    assert!(result.is_ok(), "{:?}", result.err());
    server.finish();
}

#[tokio::test]
async fn acct_missing_or_rejected_fails_before_setup() {
    for account in [None, Some("wrong")] {
        let mut steps = vec![
            ("USER test", "331 Password\r\n"),
            ("PASS secret", "332 Account required\r\n"),
        ];
        if account.is_some() {
            steps.push(("ACCT wrong", "530 Rejected\r\n"));
        }
        let server = Server::start(steps);
        let mut site = server.site();
        site.account = account.map(str::to_string);
        let error = FtpConn::open(&site, None)
            .await
            .err()
            .expect("must reject login");
        assert!(error.contains("ACCT"), "{error}");
        server.finish();
    }
}

#[tokio::test]
async fn regular_login_does_not_send_acct() {
    let server = Server::start(vec![
        ("USER test", "331 Password\r\n"),
        ("PASS secret", "230 Logged in\r\n"),
        ("TYPE I", "200 Binary\r\n"),
    ]);
    let result = FtpConn::open(&server.site(), None).await;
    assert!(result.is_ok(), "{:?}", result.err());
    server.finish();
}

async fn next_listing(rx: &std::sync::mpsc::Receiver<UiEvent>) -> String {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    loop {
        while let Ok(event) = rx.try_recv() {
            match event {
                UiEvent::RemoteList { path, .. } => return path,
                UiEvent::Notify { text, .. } => panic!("{text}"),
                _ => {}
            }
        }
        assert!(tokio::time::Instant::now() < deadline, "listing timed out");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn relative_initial_path_is_absolute_on_refresh_and_transfer() {
    let server = Server::start(vec![
        ("USER test", "331 Password\r\n"),
        ("PASS secret", "230 Logged in\r\n"),
        ("TYPE I", "200 Binary\r\n"),
        ("PWD", "257 \"/home/test\"\r\n"),
        ("CWD uploads", "250 Changed\r\n"),
        ("PWD", "257 \"/home/test/uploads\"\r\n"),
        (
            "FEAT",
            "211-Features\r\n MLST type*;size*;modify*;\r\n211 End\r\n",
        ),
        ("PASV", ""),
        ("MLSD", "DATA:type=file;size=5; report.txt\r\n"),
        ("CWD /home/test/uploads", "250 Changed\r\n"),
        ("PWD", "257 \"/home/test/uploads\"\r\n"),
        ("PASV", ""),
        ("MLSD", "DATA:type=file;size=5; report.txt\r\n"),
    ]);
    let mut site = server.site();
    site.remote_path = Some("uploads".into());
    let (tx, rx) = unbounded_channel();
    let (events, received) = std::sync::mpsc::channel();
    let task = tokio::spawn(run_session(rx, events, site, None));
    let path = next_listing(&received).await;
    assert_eq!(path, "/home/test/uploads");
    tx.send(SessionCmd::List { path: path.clone() }).unwrap();
    assert_eq!(next_listing(&received).await, path);
    drop(tx);
    task.await.unwrap();
    server.finish();

    // A fresh transfer connection starts in its login directory, so RETR must be absolute.
    let transfer_server = Server::start(vec![
        ("USER test", "331 Password\r\n"),
        ("PASS secret", "230 Logged in\r\n"),
        ("TYPE I", "200 Binary\r\n"),
        ("PASV", ""),
        ("RETR /home/test/uploads/report.txt", "DATA:hello"),
    ]);
    let mut session = FtpSession::connect(&transfer_server.site(), None)
        .await
        .unwrap();
    let file = std::env::temp_dir().join(format!(
        "rustftp-review-{}-{}.txt",
        std::process::id(),
        transfer_server.port
    ));
    let (events, _) = std::sync::mpsc::channel();
    session
        .download_file(&remote_join(&path, "report.txt"), &file, 1, 5, 0, &events)
        .await
        .unwrap();
    assert_eq!(std::fs::read(&file).unwrap(), b"hello");
    std::fs::remove_file(file).unwrap();
    drop(session);
    transfer_server.finish();
}

#[tokio::test]
async fn password_rejection_does_not_send_acct() {
    let server = Server::start(vec![
        ("USER test", "331 Password\r\n"),
        ("PASS secret", "530 Wrong password\r\n"),
    ]);
    let mut site = server.site();
    site.account = Some("billing".into());
    let error = FtpConn::open(&site, None)
        .await
        .err()
        .expect("must fail login");
    assert!(error.contains("登录失败"), "{error}");
    server.finish();
}

#[tokio::test]
async fn required_acct_must_complete_authentication() {
    let server = Server::start(vec![
        ("USER test", "332 Account required\r\n"),
        ("ACCT billing", "202 Not implemented\r\n"),
    ]);
    let mut site = server.site();
    site.account = Some("billing".into());
    let error = FtpConn::open(&site, None)
        .await
        .err()
        .expect("202 cannot complete required authentication");
    assert!(error.contains("ACCT"), "{error}");
    server.finish();
}

#[tokio::test]
async fn failed_initial_listing_restores_login_directory() {
    let server = Server::start(vec![
        ("USER test", "331 Password\r\n"),
        ("PASS secret", "230 Logged in\r\n"),
        ("TYPE I", "200 Binary\r\n"),
        ("PWD", "257 \"/home/test\"\r\n"),
        ("CWD uploads", "250 Changed\r\n"),
        ("PWD", "257 \"/home/test/uploads\"\r\n"),
        (
            "FEAT",
            "211-Features\r\n MLST type*;size*;modify*;\r\n211 End\r\n",
        ),
        ("PASV", ""),
        ("MLSD", "550 Cannot list\r\n"),
        ("CWD /home/test", "250 Restored\r\n"),
        ("PWD", "257 \"/home/test\"\r\n"),
        ("PASV", ""),
        ("MLSD", "DATA:"),
    ]);
    let mut site = server.site();
    site.remote_path = Some("uploads".into());
    let (tx, rx) = unbounded_channel();
    let (events, received) = std::sync::mpsc::channel();
    let task = tokio::spawn(run_session(rx, events, site, None));
    let mut notices = Vec::new();
    let path = tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            while let Ok(event) = received.try_recv() {
                match event {
                    UiEvent::Notify { text, .. } => notices.push(text),
                    UiEvent::RemoteList { path, .. } => return path,
                    _ => {}
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(path, "/home/test");
    assert_eq!(notices.len(), 1);
    assert!(notices[0].contains("uploads"));
    drop(tx);
    task.await.unwrap();
    server.finish();
}

#[tokio::test]
async fn session_log_reports_real_replies_and_masks_authentication() {
    let server = Server::start(vec![
        ("USER test", "331 Password\r\n"),
        ("PASS secret", "332 Account required\r\n"),
        ("ACCT billing", "230 Logged in\r\n"),
        ("TYPE I", "200 Binary\r\n"),
        ("FEAT", "211-Extensions\r\n UTF8\r\n211 End\r\n"),
        ("DELE /old.txt", "250 File deleted\r\n"),
        ("DELE /missing", "550 File unavailable\r\n"),
        ("RMD /missing", "550 Directory unavailable\r\n"),
    ]);
    let mut site = server.site();
    site.account = Some("billing".into());
    let (event_tx, events) = std::sync::mpsc::channel();
    with_ftp_events(event_tx, Some("fixture".into()), async {
        let mut conn = FtpConn::open(&site, None).await.unwrap();
        assert!(!conn.feat_mlst().await);
        conn.delete("/old.txt").await.unwrap();
        assert!(conn.delete("/missing").await.is_err());
    })
    .await;
    server.finish();

    let transcript: Vec<_> = events
        .into_iter()
        .map(|event| match event {
            UiEvent::FtpLog {
                command,
                peer,
                text,
            } => {
                assert_eq!(peer.as_deref(), Some("fixture"));
                (command, text)
            }
            other => panic!("unexpected event: {other:?}"),
        })
        .collect();
    assert_eq!(
        transcript,
        [
            (false, "220 Regression fixture"),
            (true, "USER test"),
            (false, "331 Password"),
            (true, "PASS ********"),
            (false, "332 Account required"),
            (true, "ACCT ********"),
            (false, "230 Logged in"),
            (true, "TYPE I"),
            (false, "200 Binary"),
            (true, "FEAT"),
            (false, "211-Extensions"),
            (false, " UTF8"),
            (false, "211 End"),
            (true, "DELE /old.txt"),
            (false, "250 File deleted"),
            (true, "DELE /missing"),
            (false, "550 File unavailable"),
            (true, "RMD /missing"),
            (false, "550 Directory unavailable"),
        ]
        .map(|(command, text)| (command, text.to_owned()))
    );
}

#[tokio::test]
async fn cancelling_upload_while_waiting_for_server_completion() {
    let server = Server::start(vec![
        ("USER test", "331 Password\r\n"),
        ("PASS secret", "230 Logged in\r\n"),
        ("TYPE I", "200 Binary\r\n"),
        ("SIZE /upload", "550 Missing\r\n"),
        ("PASV", ""),
        ("STOR /upload", "STALL:"),
    ]);
    let id = 2_000_000 + u64::from(server.port);
    let path = std::env::temp_dir().join(format!("cancel-upload-{}-{id}", std::process::id()));
    std::fs::write(&path, b"payload").unwrap();
    let (tx, rx) = unbounded_channel();
    let (events, mut received) = std::sync::mpsc::channel();
    let worker = tokio::spawn(run_transfers(rx, events, server.site(), None));
    tx.send(TransferTask {
        id,
        direction: crate::bus::Direction::Upload,
        remote_path: "/upload".into(),
        local_path: path.clone(),
        is_dir: false,
    })
    .unwrap();
    let check = tokio::spawn(async move {
        assert!(matches!(next_transfer_event(&mut received, false).await, UiEvent::TransferProgress { .. }));
        mark_cancelled(id);
        assert!(matches!(next_transfer_event(&mut received, true).await,
            UiEvent::TransferFinished { id: task_id, ok: false, error: Some(ref e) } if task_id == id && e.contains("取消")));
    }).await;
    worker.abort();
    let _ = worker.await;
    std::fs::remove_file(path).unwrap();
    check.unwrap();
    server.finish();
}

#[tokio::test]
async fn cancelling_connection_setup_for_transfer_and_relay() {
    for relay in [false, true] {
        let mut server = Server::start(vec![("USER test", "WAIT")]);
        let id = 3_000_000 + u64::from(server.port);
        let (events, mut received) = std::sync::mpsc::channel();
        let (tx, rx) = unbounded_channel();
        let worker = if relay {
            let site = server.site();
            tokio::spawn(crate::session::relay::run_relay(
                crate::bus::RelayTask {
                    id,
                    src_site: site.clone(),
                    src_proxy: None,
                    src_path: "/file".into(),
                    dst_site: site,
                    dst_proxy: None,
                    dst_path: "/copy".into(),
                },
                events,
            ))
        } else {
            tx.send(TransferTask {
                id,
                direction: crate::bus::Direction::Download,
                remote_path: "/file".into(),
                local_path: "/unused".into(),
                is_dir: false,
            })
            .unwrap();
            tokio::spawn(run_transfers(rx, events, server.site(), None))
        };
        let commands = std::mem::replace(&mut server.commands, std::sync::mpsc::channel().1);
        let check = tokio::spawn(async move {
            tokio::time::timeout(Duration::from_secs(2), async move {
                loop {
                    if commands.try_recv().is_ok() { break; }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }).await.unwrap();
            mark_cancelled(id);
            assert!(matches!(next_transfer_event(&mut received, true).await,
                UiEvent::TransferFinished { id: task_id, ok: false, error: Some(ref e) } if task_id == id && e.contains("取消")));
        }).await;
        worker.abort();
        let _ = worker.await;
        check.unwrap();
        server.finish();
    }
}

#[tokio::test]
async fn cancelling_queued_task_skips_connection_entirely() {
    let server = Server::start_sessions(vec![]);
    let id = 4_000_000 + u64::from(server.port);
    mark_cancelled(id);
    let (tx, rx) = unbounded_channel();
    let (events, mut received) = std::sync::mpsc::channel();
    tx.send(TransferTask {
        id,
        direction: crate::bus::Direction::Download,
        remote_path: "/file".into(),
        local_path: "/unused".into(),
        is_dir: false,
    })
    .unwrap();
    drop(tx);
    run_transfers(rx, events, server.site(), None).await;
    assert!(matches!(next_transfer_event(&mut received, true).await,
        UiEvent::TransferFinished { id: task_id, ok: false, error: Some(ref e) } if task_id == id && e.contains("取消")));
    assert!(!take_cancelled(id));
    server.finish();
}
