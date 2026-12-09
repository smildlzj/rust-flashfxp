use super::*;
use russh_sftp::protocol::{Attrs, File, FileAttributes, Handle, Name, Status, StatusCode};
use std::{collections::HashSet, path::PathBuf};

// Exercise real SFTP packets over an in-memory stream and real temporary files.
struct FilesystemServer {
    listed: HashSet<String>,
}

fn attributes(md: std::fs::Metadata) -> FileAttributes {
    FileAttributes {
        permissions: Some(if md.file_type().is_symlink() {
            0o120777
        } else if md.is_dir() {
            0o040755
        } else {
            0o100644
        }),
        ..Default::default()
    }
}

fn status(id: u32) -> Status {
    Status {
        id,
        status_code: StatusCode::Ok,
        error_message: String::new(),
        language_tag: String::new(),
    }
}

impl russh_sftp::server::Handler for FilesystemServer {
    type Error = StatusCode;
    fn unimplemented(&self) -> StatusCode {
        StatusCode::OpUnsupported
    }

    async fn stat(&mut self, id: u32, path: String) -> Result<Attrs, StatusCode> {
        Ok(Attrs {
            id,
            attrs: attributes(std::fs::metadata(path).map_err(|_| StatusCode::NoSuchFile)?),
        })
    }

    async fn lstat(&mut self, id: u32, path: String) -> Result<Attrs, StatusCode> {
        if path.ends_with("denied") {
            return Err(StatusCode::PermissionDenied);
        }
        Ok(Attrs {
            id,
            attrs: attributes(std::fs::symlink_metadata(path).map_err(|_| StatusCode::NoSuchFile)?),
        })
    }

    async fn opendir(&mut self, id: u32, path: String) -> Result<Handle, StatusCode> {
        self.listed.remove(&path);
        Ok(Handle { id, handle: path })
    }

    async fn readdir(&mut self, id: u32, handle: String) -> Result<Name, StatusCode> {
        if !self.listed.insert(handle.clone()) {
            return Err(StatusCode::Eof);
        }
        let mut files = vec![File::dummy("."), File::dummy("..")];
        for entry in std::fs::read_dir(handle).map_err(|_| StatusCode::Failure)? {
            let entry = entry.map_err(|_| StatusCode::Failure)?;
            let md = std::fs::symlink_metadata(entry.path()).map_err(|_| StatusCode::Failure)?;
            files.push(File::new(
                entry.file_name().to_string_lossy(),
                attributes(md),
            ));
        }
        Ok(Name { id, files })
    }

    async fn close(&mut self, id: u32, _handle: String) -> Result<Status, StatusCode> {
        Ok(status(id))
    }

    async fn remove(&mut self, id: u32, path: String) -> Result<Status, StatusCode> {
        if path.ends_with("denied") {
            return Err(StatusCode::PermissionDenied);
        }
        std::fs::remove_file(path).map_err(|_| StatusCode::Failure)?;
        Ok(status(id))
    }

    async fn rmdir(&mut self, id: u32, path: String) -> Result<Status, StatusCode> {
        std::fs::remove_dir(path).map_err(|_| StatusCode::Failure)?;
        Ok(status(id))
    }
}

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let sequence = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("sftp-delete-{}-{nonce}-{sequence}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        Self(root)
    }
    fn path(&self, name: &str) -> String {
        self.0.join(name).to_str().unwrap().to_owned()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn session() -> SftpBackend {
    let (client, server) = tokio::io::duplex(65536);
    russh_sftp::server::run(
        server,
        FilesystemServer {
            listed: HashSet::new(),
        },
    )
    .await;
    SftpBackend {
        sftp: SftpSession::new(client).await.unwrap(),
        cwd: "/unchanged".into(),
    }
}

#[tokio::test]
async fn deletes_nonempty_directory_without_changing_browsing_directory() {
    let fixture = Fixture::new();
    std::fs::create_dir_all(fixture.path("version/子目录/empty")).unwrap();
    std::fs::write(fixture.path("version/子目录/.hidden"), "payload").unwrap();
    std::fs::write(fixture.path("keep"), "keep").unwrap();
    let mut s = session().await;
    s.delete(&fixture.path("version")).await.unwrap();
    assert!(!fixture.0.join("version").exists());
    assert_eq!(
        std::fs::read_to_string(fixture.path("keep")).unwrap(),
        "keep"
    );
    assert_eq!(s.pwd().await.unwrap(), "/unchanged");
}

#[cfg(unix)]
#[tokio::test]
async fn deletes_links_without_following_directory_or_dangling_targets() {
    let fixture = Fixture::new();
    std::fs::create_dir(fixture.path("target")).unwrap();
    std::fs::write(fixture.path("target/keep"), "keep").unwrap();
    std::os::unix::fs::symlink(fixture.path("target"), fixture.path("link")).unwrap();
    let mut s = session().await;
    s.delete(&fixture.path("link")).await.unwrap();
    std::fs::create_dir(fixture.path("version")).unwrap();
    std::os::unix::fs::symlink(fixture.path("target"), fixture.path("version/nested")).unwrap();
    std::os::unix::fs::symlink(fixture.path("missing"), fixture.path("version/dangling")).unwrap();
    s.delete(&fixture.path("version")).await.unwrap();
    assert!(std::fs::symlink_metadata(fixture.path("link")).is_err());
    assert_eq!(
        std::fs::read_to_string(fixture.path("target/keep")).unwrap(),
        "keep"
    );
}

#[tokio::test]
async fn deletion_error_identifies_failing_child_and_preserves_parent() {
    let fixture = Fixture::new();
    std::fs::create_dir(fixture.path("version")).unwrap();
    std::fs::write(fixture.path("version/denied"), "keep").unwrap();
    let error = session()
        .await
        .delete(&fixture.path("version"))
        .await
        .unwrap_err();
    assert!(error.contains("version/denied"), "{error}");
    assert!(fixture.0.join("version/denied").exists());
}

struct StalledIoServer(Option<tokio::sync::oneshot::Sender<()>>);

impl russh_sftp::server::Handler for StalledIoServer {
    type Error = StatusCode;
    fn unimplemented(&self) -> StatusCode {
        StatusCode::OpUnsupported
    }
    async fn stat(&mut self, id: u32, _path: String) -> Result<Attrs, StatusCode> {
        Ok(Attrs {
            id,
            attrs: FileAttributes {
                size: Some(0),
                permissions: Some(0o100644),
                ..Default::default()
            },
        })
    }
    async fn open(
        &mut self,
        id: u32,
        filename: String,
        _flags: OpenFlags,
        _attrs: FileAttributes,
    ) -> Result<Handle, StatusCode> {
        Ok(Handle {
            id,
            handle: filename,
        })
    }
    async fn read(
        &mut self,
        _id: u32,
        _handle: String,
        _offset: u64,
        _len: u32,
    ) -> Result<russh_sftp::protocol::Data, StatusCode> {
        if let Some(entered) = self.0.take() {
            let _ = entered.send(());
        }
        std::future::pending().await
    }
    async fn write(
        &mut self,
        _id: u32,
        _handle: String,
        _offset: u64,
        _data: Vec<u8>,
    ) -> Result<Status, StatusCode> {
        if let Some(entered) = self.0.take() {
            let _ = entered.send(());
        }
        std::future::pending().await
    }
}

#[tokio::test]
async fn cancellation_interrupts_stalled_sftp_read_and_write_requests() {
    for upload in [false, true] {
        let fixture = Fixture::new();
        let local = fixture.0.join("file");
        if upload {
            std::fs::write(&local, "payload").unwrap();
        }
        let (client, server) = tokio::io::duplex(65536);
        let (entered_tx, entered) = tokio::sync::oneshot::channel();
        russh_sftp::server::run(server, StalledIoServer(Some(entered_tx))).await;
        let mut s = SftpBackend {
            sftp: SftpSession::new(client).await.unwrap(),
            cwd: "/".into(),
        };
        let id = if upload { 6_000_001 } else { 6_000_000 };
        let (events, _received) = std::sync::mpsc::channel();
        let transfer = tokio::spawn(async move {
            super::super::ftp::cancellable(id, async {
                if upload {
                    s.upload_file(&local, "/file", id, 0, &events).await
                } else {
                    s.download_file("/file", &local, id, 100, 0, &events).await
                }
            })
            .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), entered)
            .await
            .unwrap()
            .unwrap();
        super::super::ftp::mark_cancelled(id);
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), transfer)
            .await
            .unwrap()
            .unwrap();
        assert!(result.unwrap_err().contains("取消"));
        assert!(!super::super::ftp::take_cancelled(id));
    }
}
