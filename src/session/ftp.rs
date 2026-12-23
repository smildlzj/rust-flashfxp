use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::mpsc::Sender;

use async_std::io::{ReadExt, WriteExt};
use suppaftp::{AsyncFtpStream, Mode, Status};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

use crate::bus::{remote_join, Entry, TransferTask, UiCmd, UiEvent};
use crate::session::ftp_log::with_ftp_events;
use crate::session::make_decoder;
use crate::session::proxy::dial_via_proxy;
use crate::session::tls::make_connector;
use crate::session::RemoteSession;
use crate::store::{Proxy, Site};

/// 明文 / TLS 控制连接统一封装（两种变体的流类型不同，用枚举 + 宏在每个变体内实例化逻辑）
pub struct FtpConn {
    stream: FtpStream,
    path_encoding: PathEncoding,
}

enum FtpStream {
    Plain(AsyncFtpStream),
    Tls(suppaftp::AsyncRustlsFtpStream),
}

/// 命令中路径的编码：服务器文件名不是 UTF-8 时（如 GBK 站点），列目录按该编码解码，
/// CWD/RETR/DELE 等命令里的路径也必须用同一编码发出；suppaftp 只能发 UTF-8，因此走原始字节命令。
#[derive(Clone, Copy, PartialEq, Debug)]
enum PathEncoding {
    Utf8,
    Legacy(&'static encoding_rs::Encoding),
    /// auto 模式尚未判定：先按 UTF-8 发送，中文路径失败时按 GBK 重试
    Auto,
}

impl PathEncoding {
    fn for_site(encoding: &str) -> Self {
        match encoding {
            "gbk" => Self::Legacy(encoding_rs::GBK),
            "big5" => Self::Legacy(encoding_rs::BIG5),
            "shift_jis" => Self::Legacy(encoding_rs::SHIFT_JIS),
            _ => Self::Auto,
        }
    }

    /// 列表含非 ASCII 字节时才能判定：能按 UTF-8 严格解码即视为 UTF-8 站点，否则按 GBK。
    /// 纯 ASCII 列表两种编码都说得通，不做结论。
    fn from_listing(raw: &[u8]) -> Option<Self> {
        if raw.is_ascii() {
            return None;
        }
        Some(if std::str::from_utf8(raw).is_ok() {
            Self::Utf8
        } else {
            Self::Legacy(encoding_rs::GBK)
        })
    }

    fn is_auto(self) -> bool {
        matches!(self, Self::Auto { .. })
    }

    fn decode(self, bytes: &[u8]) -> String {
        match self {
            Self::Legacy(enc) => enc.decode(bytes).0.into_owned(),
            _ => String::from_utf8_lossy(bytes).into_owned(),
        }
    }

    fn encode(self, path: &str) -> Vec<u8> {
        match self {
            Self::Utf8 | Self::Auto => path.as_bytes().to_vec(),
            Self::Legacy(enc) => enc.encode(path).0.into_owned(),
        }
    }
}

macro_rules! arm2 {
    ($self:ident, $f:ident => $body:block) => {
        match &mut $self.stream {
            FtpStream::Plain($f) => $body,
            FtpStream::Tls($f) => $body,
        }
    };
}

macro_rules! fwd {
    ($self:ident . $m:ident($($a:expr),*)) => {
        arm2!($self, f => { f.$m($($a),*).await })
    };
}

/// 明文连接的原始字节命令（路径按服务器编码发送）。补一条与 suppaftp 同格式的控制通道日志，
/// 让会话日志里仍能看到该命令；响应仍由 suppaftp 读取，因此回复日志不受影响。
async fn raw_command(
    f: &mut AsyncFtpStream,
    verb: &str,
    arg: Option<(&[u8], &str)>,
    expected: &[Status],
) -> Result<suppaftp::types::Response, String> {
    let mut line = verb.as_bytes().to_vec();
    match arg {
        Some((bytes, display)) => {
            line.push(b' ');
            line.extend_from_slice(bytes);
            log::trace!(target: "suppaftp::async_ftp", "CC OUT: {verb} {display}");
        }
        None => log::trace!(target: "suppaftp::async_ftp", "CC OUT: {verb}"),
    }
    line.extend_from_slice(b"\r\n");
    f.get_ref()
        .write_all(&line)
        .await
        .map_err(|e| crate::localized!("发送 {verb} 命令失败: {e}", "Failed to send {verb} command: {e}"))?;
    f.read_response_in(expected)
        .await
        .map_err(|e| crate::localized!("{verb} 失败: {e}", "{verb} failed: {e}"))
}

/// PASV → 数据连接（经代理时同样走代理）
async fn open_data_connection(
    f: &mut AsyncFtpStream,
    control_host: &str,
    proxy: Option<&Proxy>,
) -> Result<async_std::net::TcpStream, String> {
    let resp = f
        .custom_command("PASV", &[Status::PassiveMode])
        .await
        .map_err(|e| crate::localized!("进入被动模式失败: {e}", "Failed to enter passive mode: {e}"))?;
    let body = String::from_utf8_lossy(&resp.body).to_string();
    let (ip, port) = parse_pasv(&body)
        .ok_or_else(|| crate::localized!("解析被动模式地址失败: {body}", "Failed to parse passive mode address: {body}"))?;
    let connect_ip = pick_data_ip(&ip, control_host);
    match proxy {
        Some(p) => dial_via_proxy(p, &connect_ip, port).await,
        None => async_std::net::TcpStream::connect((connect_ip.as_str(), port))
            .await
            .map_err(|e| crate::localized!("建立数据连接失败: {e}", "Failed to establish data connection: {e}")),
    }
}

/// 数据连接结束后的收尾响应（226/250/426）
async fn finish_data_command(f: &mut AsyncFtpStream, what: &str) -> Result<(), String> {
    f.read_response_in(&[
        Status::ClosingDataConnection,
        Status::RequestedFileActionOk,
        Status::Closing,
    ])
    .await
    .map(|_| ())
    .map_err(|e| crate::localized!("{what}收尾失败: {e}", "Failed to finish {what}: {e}"))
}

/// 会话：连接 + 解码器 + MLSD 支持缓存
pub struct FtpSession {
    conn: FtpConn,
    decoder: Box<dyn Fn(&[u8]) -> String + Send + Sync>,
    mlsd_supported: Option<bool>,
    control_host: String,
    timezone_offset_minutes: Option<i32>,
    proxy: Option<Proxy>,
}

impl FtpConn {
    pub async fn open(site: &Site, proxy: Option<&Proxy>) -> Result<Self, String> {
        let host = site.host.as_str();
        let stream = match site.protocol.as_str() {
            "sftp" => return Err(crate::localized!("SFTP 由独立后端处理", "SFTP is handled by a separate backend")),
            "ftps_implicit" => {
                if proxy.is_some() {
                    return Err(crate::localized!("隐式 FTPS 暂不支持经代理连接", "Implicit FTPS connections through a proxy are not supported yet"));
                }
                let connector = make_connector(site);
                let ftp: suppaftp::AsyncRustlsFtpStream =
                    suppaftp::ImplAsyncFtpStream::connect_secure_implicit(
                        (host, site.port),
                        connector,
                        &tls_domain(site),
                    )
                    .await
                    .map_err(|e| crate::localized!("连接失败: {e}", "Connection failed: {e}"))?;
                FtpStream::Tls(ftp)
            }
            "ftps_explicit" => {
                // 显式 TLS：先以目标 TLS 类型建立明文连接，再 AUTH TLS 升级
                let plain = dial_typed(site, proxy).await?;
                let connector = make_connector(site);
                let ftp = plain
                    .into_secure(connector, &tls_domain(site))
                    .await
                    .map_err(|e| crate::localized!("TLS 协商失败: {e}", "TLS negotiation failed: {e}"))?;
                FtpStream::Tls(ftp)
            }
            _ => FtpStream::Plain(dial_plain(site, proxy).await?),
        };
        let mut conn = Self {
            stream,
            path_encoding: PathEncoding::for_site(&site.encoding),
        };
        conn.login_and_setup(site).await?;
        Ok(conn)
    }

    async fn login_and_setup(&mut self, site: &Site) -> Result<(), String> {
        arm2!(self, f => {
            let account = site.account.as_deref().filter(|a| !a.trim().is_empty());
            if account.is_some_and(|a| a.contains(['\r', '\n'])) {
                return Err(crate::localized!("ACCT 账号不能包含换行符", "ACCT account must not contain line breaks"));
            }
            // suppaftp::login only accepts 230/331. A consumed 332 response means
            // continue authentication with ACCT, not retry USER/PASS.
            let needs_account = match f.login(
                site.username.as_deref().unwrap_or("anonymous"),
                site.password.as_deref().unwrap_or(""),
            ).await {
                Ok(()) => false,
                Err(suppaftp::FtpError::UnexpectedResponse(response))
                    if response.status == Status::LoginNeedAccount => true,
                Err(e) => return Err(crate::localized!("登录失败: {e}", "Login failed: {e}")),
            };
            if needs_account && account.is_none() {
                return Err(crate::localized!("服务器要求 ACCT 账号，请在站点高级设置中填写", "The server requires an ACCT account; enter it in the advanced site settings"));
            }
            if let Some(account) = account {
                let expected = if needs_account {
                    &[Status::LoggedIn][..]
                } else {
                    &[Status::LoggedIn, Status::CommandOk, Status::CommandNotImplemented][..]
                };
                f.custom_command(format!("ACCT {account}"), expected).await
                    .map_err(|e| crate::localized!("ACCT 账号认证失败: {e}", "ACCT account authentication failed: {e}"))?;
            }
            f.transfer_type(suppaftp::types::FileType::Binary)
                .await
                .map_err(|e| crate::localized!("设置二进制模式失败: {e}", "Failed to set binary mode: {e}"))?;
            if !site.passive_mode {
                f.set_mode(Mode::Active);
            }
            Ok(())
        })
    }

    /// 编码未判定时中文路径按 UTF-8 失败，很可能服务器用的是 GBK：切换后由调用方按 GBK 重试一次
    fn should_retry_as_gbk(&self, path: &str) -> bool {
        self.path_encoding.is_auto() && !path.is_ascii() && matches!(self.stream, FtpStream::Plain(_))
    }

    fn switch_to_gbk(&mut self) {
        self.path_encoding = PathEncoding::Legacy(encoding_rs::GBK);
    }

    /// GBK 重试仍失败则回到未判定状态，避免把 UTF-8 服务器误判成 GBK
    fn restore_if_unresolved(&mut self, result: &Result<(), String>) {
        if result.is_err() {
            self.path_encoding = PathEncoding::Auto;
        }
    }

    /// 非 UTF-8 站点的明文连接：路径需按服务器编码以原始字节发送
    fn needs_raw_paths(&self) -> bool {
        matches!(self.path_encoding, PathEncoding::Legacy(_)) && matches!(self.stream, FtpStream::Plain(_))
    }

    /// 用目录列表字节判定 auto 模式的编码（仅未判定时生效，判定后不再翻转）
    fn detect_from_listing(&mut self, raw: &[u8]) {
        if self.path_encoding.is_auto() {
            if let Some(detected) = PathEncoding::from_listing(raw) {
                self.path_encoding = detected;
            }
        }
    }

    fn plain_mut(&mut self) -> Result<&mut AsyncFtpStream, String> {
        match &mut self.stream {
            FtpStream::Plain(f) => Ok(f),
            FtpStream::Tls(_) => Err(crate::localized!("内部错误：TLS 连接不支持原始字节命令", "Internal error: raw commands are not supported on TLS connections")),
        }
    }

    /// 发送带路径的原始命令；`expected` 为可接受的响应码
    async fn raw_path_command(&mut self, verb: &str, path: &str, expected: &[Status]) -> Result<suppaftp::types::Response, String> {
        let bytes = self.path_encoding.encode(path);
        raw_command(self.plain_mut()?, verb, Some((bytes.as_slice(), path)), expected).await
    }

    async fn cwd(&mut self, path: &str) -> Result<(), String> {
        let result = if self.needs_raw_paths() {
            self.raw_path_command("CWD", path, &[Status::RequestedFileActionOk]).await.map(|_| ())
        } else {
            let result = fwd!(self.cwd(path)).map_err(|e| e.to_string());
            if result.is_err() && self.should_retry_as_gbk(path) {
                self.switch_to_gbk();
                let retried = self.raw_path_command("CWD", path, &[Status::RequestedFileActionOk]).await.map(|_| ());
                self.restore_if_unresolved(&retried);
                return retried;
            }
            result
        };
        result.map_err(|e| crate::localized!("切换目录失败: {e}", "Failed to change directory: {e}"))
    }

    /// 服务器回显的路径（如 PWD 的 257 "<path>"）同样是服务器编码，原始模式下需自行解析
    async fn pwd(&mut self) -> Result<String, String> {
        let pwd_err = |e: String| crate::localized!("获取当前目录失败: {e}", "Failed to get current directory: {e}");
        if self.needs_raw_paths() {
            let resp = self
                .plain_mut()?
                .custom_command("PWD", &[Status::PathCreated])
                .await
                .map_err(|e| pwd_err(e.to_string()))?;
            let text = self.path_encoding.decode(&resp.body);
            let path = match (text.find('"'), text.rfind('"')) {
                (Some(start), Some(end)) if end > start => text[start + 1..end].to_string(),
                _ => text.trim().to_string(),
            };
            return Ok(path);
        }
        fwd!(self.pwd()).map_err(|e| pwd_err(e.to_string()))
    }

    async fn mkdir(&mut self, path: &str) -> Result<(), String> {
        let result = if self.needs_raw_paths() {
            self.raw_path_command("MKD", path, &[Status::PathCreated]).await.map(|_| ())
        } else {
            fwd!(self.mkdir(path)).map_err(|e| e.to_string())
        };
        result.map_err(|e| crate::localized!("创建目录失败: {e}", "Failed to create directory: {e}"))
    }

    async fn delete(&mut self, path: &str) -> Result<(), String> {
        let delete_err = |e: String| crate::localized!("删除失败: {e}", "Deletion failed: {e}");
        if self.needs_raw_paths() {
            if self.raw_path_command("DELE", path, &[Status::RequestedFileActionOk]).await.is_ok() {
                return Ok(());
            }
            return self
                .raw_path_command("RMD", path, &[Status::RequestedFileActionOk])
                .await
                .map(|_| ())
                .map_err(delete_err);
        }
        match fwd!(self.rm(path)) {
            Ok(_) => Ok(()),
            Err(e) => fwd!(self.rmdir(path)).map_err(|_| delete_err(e.to_string())),
        }
    }

    async fn rename(&mut self, from: &str, to: &str) -> Result<(), String> {
        let rename_err = |e: String| crate::localized!("重命名失败: {e}", "Rename failed: {e}");
        if self.needs_raw_paths() {
            self.raw_path_command("RNFR", from, &[Status::RequestFilePending]).await.map_err(rename_err)?;
            return self
                .raw_path_command("RNTO", to, &[Status::RequestedFileActionOk])
                .await
                .map(|_| ())
                .map_err(rename_err);
        }
        fwd!(self.rename(from, to)).map_err(|e| rename_err(e.to_string()))
    }

    async fn size(&mut self, path: &str) -> Option<u64> {
        if self.needs_raw_paths() {
            let resp = self.raw_path_command("SIZE", path, &[Status::File]).await.ok()?;
            return parse_size_reply(&resp.body);
        }
        let size = fwd!(self.size(path)).ok().map(|s: usize| s as u64);
        if size.is_none() && self.should_retry_as_gbk(path) {
            self.switch_to_gbk();
            let retried = self
                .raw_path_command("SIZE", path, &[Status::File])
                .await
                .ok()
                .and_then(|resp| parse_size_reply(&resp.body));
            if retried.is_none() {
                self.path_encoding = PathEncoding::Auto;
            }
            return retried;
        }
        size
    }

    async fn feat_mlst(&mut self) -> bool {
        arm2!(self, f => {
            match f.feat().await {
                Ok(features) => features.contains_key("MLST"),
                Err(_) => false,
            }
        })
    }

    /// TLS 会话走 suppaftp 的行接口（内部已 UTF-8 lossy；旧式 GBK+FTPS 组合罕见，暂不处理）
    async fn string_lines(&mut self, path: Option<&str>, mlsd: bool) -> Result<Vec<String>, String> {
        let p = path.map(|s| s.to_string());
        arm2!(self, f => {
            if mlsd {
                f.mlsd(p.as_deref()).await.map_err(|e| crate::localized!("列出目录失败: {e}", "Failed to list directory: {e}"))
            } else {
                match f.list(p.as_deref()).await {
                    Ok(lines) => Ok(lines),
                    Err(e) => f
                        .nlst(p.as_deref())
                        .await
                        .map_err(|_| crate::localized!("列出目录失败: {e}", "Failed to list directory: {e}")),
                }
            }
        })
    }

    /// 原始字节目录列表（明文连接）：PASV → 自建数据连接 → LIST/MLSD → 读原始字节。
    /// 保证 GBK 等非 UTF-8 文件名不丢失字节；带路径时路径按服务器编码发送。
    async fn raw_lines(&mut self, control_host: &str, proxy: Option<&Proxy>, path: Option<&str>, mlsd: bool) -> Result<Vec<u8>, String> {
        let verb = if mlsd { "MLSD" } else { "LIST" };
        let arg = path.map(|p| (self.path_encoding.encode(p), p));
        let f = self.plain_mut()?;
        let mut data = open_data_connection(f, control_host, proxy).await?;
        let list_err = |e: String| crate::localized!("发送列表命令失败: {e}", "Failed to send directory listing command: {e}");
        let read_err = |e: std::io::Error| crate::localized!("读取目录数据失败: {e}", "Failed to read directory data: {e}");
        let mut buf = Vec::new();
        // 数据连接先于 LIST 建立；读取失败也要读完收尾响应，避免控制连接残留未处理回复
        let arg = arg.as_ref().map(|(b, p)| (b.as_slice(), *p));
        raw_command(f, verb, arg, &[Status::AboutToSend, Status::AlreadyOpen]).await.map_err(list_err)?;
        let read_result = data.read_to_end(&mut buf).await.map_err(read_err);
        drop(data);
        finish_data_command(self.plain_mut()?, "列表命令").await?;
        read_result?;
        Ok(buf)
    }

    /// 下载单个文件到本地（断点续传 REST）。宏内实例化避免跨 TLS/明文流类型擦除。
    async fn download_file(
        &mut self,
        remote: &str,
        local: &Path,
        id: u64,
        total: u64,
        base: u64,
        event_tx: &Sender<UiEvent>,
        control_host: &str,
        proxy: Option<&Proxy>,
    ) -> Result<(), String> {
        if self.needs_raw_paths() {
            return self.raw_download_file(remote, local, id, total, base, event_tx, control_host, proxy).await;
        }
        let result = arm2!(self, f => {
            let offset = std::fs::metadata(local).map(|m| m.len()).unwrap_or(0);
            if total > 0 && offset >= total {
                return Ok(());
            }
            if offset > 0 {
                f.resume_transfer(offset as usize)
                    .await
                    .map_err(|e| crate::localized!("续传失败: {e}", "Failed to resume transfer: {e}"))?;
            }
            let mut stream = f
                .retr_as_stream(remote)
                .await
                .map_err(|e| crate::localized!("下载失败: {e}", "Download failed: {e}"))?;
            let mut file = tokio::fs::OpenOptions::new()
                .create(true)
                .write(offset == 0)
                .append(offset > 0)
                .open(local)
                .await
                .map_err(|e| crate::localized!("打开本地文件失败: {e}", "Failed to open local file: {e}"))?;
            let mut buf = vec![0u8; 256 * 1024];
            let mut transferred = base + offset;
            loop {
                let n = stream
                    .read(&mut buf)
                    .await
                    .map_err(|e| crate::localized!("读取数据失败: {e}", "Failed to read data: {e}"))?;
                if n == 0 {
                    break;
                }
                file.write_all(&buf[..n])
                    .await
                    .map_err(|e| crate::localized!("写入本地文件失败: {e}", "Failed to write local file: {e}"))?;
                transferred += n as u64;
                let _ = event_tx.send(UiEvent::TransferProgress { id, transferred });
            }
            file.flush().await.map_err(|e| crate::localized!("写入失败: {e}", "Write failed: {e}"))?;
            drop(file);
            f.finalize_retr_stream(stream)
                .await
                .map_err(|e| crate::localized!("下载数据流收尾失败: {e}", "Failed to finish download stream: {e}"))?;
            Ok(())
        });
        if result.as_ref().is_err_and(|e: &String| e.starts_with("下载失败") || e.starts_with("Download failed")) && self.should_retry_as_gbk(remote) {
            self.switch_to_gbk();
            let retried = self.raw_download_file(remote, local, id, total, base, event_tx, control_host, proxy).await;
            self.restore_if_unresolved(&retried);
            return retried;
        }
        result
    }

    /// 上传单个文件（远端已存在部分时 APPE 续传）
    async fn upload_file(
        &mut self,
        local: &Path,
        remote: &str,
        id: u64,
        base: u64,
        event_tx: &Sender<UiEvent>,
        control_host: &str,
        proxy: Option<&Proxy>,
    ) -> Result<(), String> {
        if self.needs_raw_paths() {
            return self.raw_upload_file(local, remote, id, base, event_tx, control_host, proxy).await;
        }
        let result = arm2!(self, f => {
            let size = std::fs::metadata(local).map(|m| m.len()).unwrap_or(0);
            let remote_size = f.size(remote).await.unwrap_or(0) as u64;
            let offset = if remote_size > 0 && remote_size < size { remote_size } else { 0 };
            let mut stream = if offset > 0 {
                f.append_with_stream(remote)
                    .await
                    .map_err(|e| crate::localized!("续传打开远程文件失败: {e}", "Failed to open remote file for resume: {e}"))?
            } else {
                f.put_with_stream(remote)
                    .await
                    .map_err(|e| crate::localized!("上传失败: {e}", "Upload failed: {e}"))?
            };
            let mut file = tokio::fs::File::open(local)
                .await
                .map_err(|e| crate::localized!("打开本地文件失败: {e}", "Failed to open local file: {e}"))?;
            if offset > 0 {
                file.seek(std::io::SeekFrom::Start(offset))
                    .await
                    .map_err(|e| crate::localized!("本地文件定位失败: {e}", "Failed to seek local file: {e}"))?;
            }
            let mut buf = vec![0u8; 256 * 1024];
            let mut transferred = base + offset;
            loop {
                let n = file.read(&mut buf).await.map_err(|e| crate::localized!("读取本地文件失败: {e}", "Failed to read local file: {e}"))?;
                if n == 0 {
                    break;
                }
                stream.write_all(&buf[..n])
                    .await
                    .map_err(|e| crate::localized!("发送数据失败: {e}", "Failed to send data: {e}"))?;
                transferred += n as u64;
                let _ = event_tx.send(UiEvent::TransferProgress { id, transferred });
            }
            f.finalize_put_stream(stream)
                .await
                .map_err(|e| crate::localized!("上传数据流收尾失败: {e}", "Failed to finish upload stream: {e}"))?;
            Ok(())
        });
        if result.as_ref().is_err_and(|e: &String| e.starts_with("上传失败") || e.starts_with("Upload failed")) && self.should_retry_as_gbk(remote) {
            self.switch_to_gbk();
            let retried = self.raw_upload_file(local, remote, id, base, event_tx, control_host, proxy).await;
            self.restore_if_unresolved(&retried);
            return retried;
        }
        result
    }

    /// 非 UTF-8 站点的下载：RETR 路径按服务器编码发送，其余流程同上
    #[allow(clippy::too_many_arguments)]
    async fn raw_download_file(
        &mut self,
        remote: &str,
        local: &Path,
        id: u64,
        total: u64,
        base: u64,
        event_tx: &Sender<UiEvent>,
        control_host: &str,
        proxy: Option<&Proxy>,
    ) -> Result<(), String> {
        let offset = std::fs::metadata(local).map(|m| m.len()).unwrap_or(0);
        if total > 0 && offset >= total {
            return Ok(());
        }
        let bytes = self.path_encoding.encode(remote);
        let f = self.plain_mut()?;
        if offset > 0 {
            f.resume_transfer(offset as usize)
                .await
                .map_err(|e| crate::localized!("续传失败: {e}", "Failed to resume transfer: {e}"))?;
        }
        let mut data = open_data_connection(f, control_host, proxy).await?;
        raw_command(f, "RETR", Some((bytes.as_slice(), remote)), &[Status::AboutToSend, Status::AlreadyOpen])
            .await
            .map_err(|e| crate::localized!("下载失败: {e}", "Download failed: {e}"))?;
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .write(offset == 0)
            .append(offset > 0)
            .open(local)
            .await
            .map_err(|e| crate::localized!("打开本地文件失败: {e}", "Failed to open local file: {e}"))?;
        let mut buf = vec![0u8; 256 * 1024];
        let mut transferred = base + offset;
        let copy_result = loop {
            let n = match data.read(&mut buf).await {
                Ok(n) => n,
                Err(e) => break Err(crate::localized!("读取数据失败: {e}", "Failed to read data: {e}")),
            };
            if n == 0 {
                break Ok(());
            }
            if let Err(e) = file.write_all(&buf[..n]).await {
                break Err(crate::localized!("写入本地文件失败: {e}", "Failed to write to local file: {e}"));
            }
            transferred += n as u64;
            let _ = event_tx.send(UiEvent::TransferProgress { id, transferred });
        };
        let flush_result = file.flush().await.map_err(|e| crate::localized!("写入失败: {e}", "Write failed: {e}"));
        drop(file);
        drop(data);
        finish_data_command(self.plain_mut()?, "下载数据流").await?;
        copy_result?;
        flush_result?;
        Ok(())
    }

    /// 非 UTF-8 站点的上传：SIZE / STOR / APPE 路径按服务器编码发送
    async fn raw_upload_file(
        &mut self,
        local: &Path,
        remote: &str,
        id: u64,
        base: u64,
        event_tx: &Sender<UiEvent>,
        control_host: &str,
        proxy: Option<&Proxy>,
    ) -> Result<(), String> {
        let size = std::fs::metadata(local).map(|m| m.len()).unwrap_or(0);
        let bytes = self.path_encoding.encode(remote);
        let f = self.plain_mut()?;
        let remote_size = raw_command(f, "SIZE", Some((bytes.as_slice(), remote)), &[Status::File])
            .await
            .ok()
            .and_then(|resp| parse_size_reply(&resp.body))
            .unwrap_or(0);
        let offset = if remote_size > 0 && remote_size < size { remote_size } else { 0 };
        let verb = if offset > 0 { "APPE" } else { "STOR" };
        let mut data = open_data_connection(f, control_host, proxy).await?;
        let open_err = |e: String| {
            if offset > 0 {
                crate::localized!("续传打开远程文件失败: {e}", "Failed to open remote file for resume: {e}")
            } else {
                crate::localized!("上传失败: {e}", "Upload failed: {e}")
            }
        };
        raw_command(f, verb, Some((bytes.as_slice(), remote)), &[Status::AlreadyOpen, Status::AboutToSend])
            .await
            .map_err(open_err)?;
        let mut file = tokio::fs::File::open(local)
            .await
            .map_err(|e| crate::localized!("打开本地文件失败: {e}", "Failed to open local file: {e}"))?;
        if offset > 0 {
            file.seek(std::io::SeekFrom::Start(offset))
                .await
                .map_err(|e| crate::localized!("本地文件定位失败: {e}", "Failed to seek local file: {e}"))?;
        }
        let mut buf = vec![0u8; 256 * 1024];
        let mut transferred = base + offset;
        let copy_result = loop {
            let n = match file.read(&mut buf).await {
                Ok(n) => n,
                Err(e) => break Err(crate::localized!("读取本地文件失败: {e}", "Failed to read local file: {e}")),
            };
            if n == 0 {
                break Ok(());
            }
            if let Err(e) = data.write_all(&buf[..n]).await {
                break Err(crate::localized!("发送数据失败: {e}", "Failed to send data: {e}"));
            }
            transferred += n as u64;
            let _ = event_tx.send(UiEvent::TransferProgress { id, transferred });
        };
        drop(data);
        finish_data_command(self.plain_mut()?, "上传数据流").await?;
        copy_result
    }
}

/// suppaftp 的 rustls 连接器只接受 DNS 名；IP 直连站点用占位名（配合"忽略证书错误"）
fn tls_domain(site: &Site) -> String {
    let host = site.host.as_str();
    if parse_ipv4(host).is_some() {
        "localhost".to_string()
    } else {
        host.to_string()
    }
}

/// PASV 数据连接同样经代理建立（builder 要求 'static，故克隆代理配置）
fn proxy_passive_stream_builder(
    proxy: &Proxy,
) -> impl Fn(SocketAddr) -> Pin<Box<dyn Future<Output = Result<async_std::net::TcpStream, suppaftp::FtpError>> + Send + Sync>>
       + Send
       + Sync
       + 'static {
    let proxy = proxy.clone();
    move |addr: SocketAddr| {
        let proxy = proxy.clone();
        Box::pin(async move {
            dial_via_proxy(&proxy, &addr.ip().to_string(), addr.port())
                .await
                .map_err(|e| suppaftp::FtpError::ConnectionError(std::io::Error::new(std::io::ErrorKind::Other, e)))
        })
    }
}

async fn dial_plain(site: &Site, proxy: Option<&Proxy>) -> Result<AsyncFtpStream, String> {
    match proxy {
        Some(p) => {
            let stream = dial_via_proxy(p, &site.host, site.port).await?;
            let ftp = AsyncFtpStream::connect_with_stream(stream)
                .await
                .map_err(|e| crate::localized!("经代理连接失败: {e}", "Connection through proxy failed: {e}"))?;
            Ok(ftp.passive_stream_builder(proxy_passive_stream_builder(p)))
        }
        None => AsyncFtpStream::connect((site.host.as_str(), site.port))
            .await
            .map_err(|e| crate::localized!("连接失败: {e}", "Connection failed: {e}")),
    }
}

/// 以 TLS 目标类型建明文连接（供 AUTH TLS 升级）
async fn dial_typed(
    site: &Site,
    proxy: Option<&Proxy>,
) -> Result<suppaftp::AsyncRustlsFtpStream, String> {
    match proxy {
        Some(p) => {
            let stream = dial_via_proxy(p, &site.host, site.port).await?;
            let ftp = suppaftp::ImplAsyncFtpStream::connect_with_stream(stream)
                .await
                .map_err(|e| crate::localized!("经代理连接失败: {e}", "Connection through proxy failed: {e}"))?;
            Ok(ftp.passive_stream_builder(proxy_passive_stream_builder(p)))
        }
        None => suppaftp::ImplAsyncFtpStream::connect((site.host.as_str(), site.port))
            .await
            .map_err(|e| crate::localized!("连接失败: {e}", "Connection failed: {e}")),
    }
}

impl FtpConn {
    /// 流水线读取：从远程文件读数据块发送到通道（站点互传用；成功时发送 End）
    async fn read_chunks(
        &mut self,
        remote: &str,
        id: u64,
        base: u64,
        data_tx: tokio::sync::mpsc::Sender<crate::bus::PipeMsg>,
        event_tx: &Sender<UiEvent>,
        control_host: &str,
        proxy: Option<&Proxy>,
    ) -> Result<(), String> {
        if self.needs_raw_paths() {
            let bytes = self.path_encoding.encode(remote);
            let f = self.plain_mut()?;
            let mut data = open_data_connection(f, control_host, proxy).await?;
            raw_command(f, "RETR", Some((bytes.as_slice(), remote)), &[Status::AboutToSend, Status::AlreadyOpen])
                .await
                .map_err(|e| crate::localized!("打开远程源文件失败: {e}", "Failed to open remote source file: {e}"))?;
            let mut buf = vec![0u8; 256 * 1024];
            let mut transferred = base;
            let read_result = loop {
                let n = match data.read(&mut buf).await {
                    Ok(n) => n,
                    Err(e) => break Err(crate::localized!("读取源数据失败: {e}", "Failed to read source data: {e}")),
                };
                if n == 0 {
                    break Ok(());
                }
                if data_tx.send(crate::bus::PipeMsg::Data(buf[..n].to_vec())).await.is_err() {
                    break Ok(()); // 目标端已放弃
                }
                transferred += n as u64;
                let _ = event_tx.send(UiEvent::TransferProgress { id, transferred });
            };
            drop(data);
            finish_data_command(self.plain_mut()?, "源数据流").await?;
            let _ = data_tx.send(crate::bus::PipeMsg::End).await;
            return read_result;
        }
        let result = arm2!(self, f => {
            let mut stream = f
                .retr_as_stream(remote)
                .await
                .map_err(|e| crate::localized!("打开远程源文件失败: {e}", "Failed to open remote source file: {e}"))?;
            let mut buf = vec![0u8; 256 * 1024];
            let mut transferred = base;
            loop {
                let n = stream
                    .read(&mut buf)
                    .await
                    .map_err(|e| crate::localized!("读取源数据失败: {e}", "Failed to read source data: {e}"))?;
                if n == 0 {
                    break;
                }
                if data_tx
                    .send(crate::bus::PipeMsg::Data(buf[..n].to_vec()))
                    .await
                    .is_err()
                {
                    break; // 目标端已放弃
                }
                transferred += n as u64;
                let _ = event_tx.send(UiEvent::TransferProgress { id, transferred });
            }
            f.finalize_retr_stream(stream)
                .await
                .map_err(|e| crate::localized!("源数据流收尾失败: {e}", "Failed to finish source stream: {e}"))?;
            let _ = data_tx.send(crate::bus::PipeMsg::End).await;
            Ok(())
        });
        if result.as_ref().is_err_and(|e: &String| e.starts_with("打开远程源文件失败") || e.starts_with("Failed to open remote source file")) && self.should_retry_as_gbk(remote) {
            self.switch_to_gbk();
            let retried = Box::pin(self.read_chunks(remote, id, base, data_tx.clone(), event_tx, control_host, proxy)).await;
            self.restore_if_unresolved(&retried);
            return retried;
        }
        result
    }

    /// 流水线写入：消费数据块写入远程文件（收到 End 表示成功）
    async fn write_chunks(
        &mut self,
        remote: &str,
        mut data_rx: tokio::sync::mpsc::Receiver<crate::bus::PipeMsg>,
        control_host: &str,
        proxy: Option<&Proxy>,
    ) -> Result<(), String> {
        if self.needs_raw_paths() {
            let bytes = self.path_encoding.encode(remote);
            let f = self.plain_mut()?;
            let mut data = open_data_connection(f, control_host, proxy).await?;
            raw_command(f, "STOR", Some((bytes.as_slice(), remote)), &[Status::AlreadyOpen, Status::AboutToSend])
                .await
                .map_err(|e| crate::localized!("打开远程目标文件失败: {e}", "Failed to open remote destination file: {e}"))?;
            let mut complete = false;
            while let Some(msg) = data_rx.recv().await {
                match msg {
                    crate::bus::PipeMsg::Data(b) => {
                        data.write_all(&b)
                            .await
                            .map_err(|e| crate::localized!("写入目标数据失败: {e}", "Failed to write destination data: {e}"))?;
                    }
                    crate::bus::PipeMsg::End => {
                        complete = true;
                        break;
                    }
                }
            }
            drop(data);
            finish_data_command(self.plain_mut()?, "目标数据流").await?;
            if !complete {
                return Err(crate::localized!("源端读取中断", "Source read interrupted"));
            }
            return Ok(());
        }
        let result = arm2!(self, f => {
            let mut stream = f
                .put_with_stream(remote)
                .await
                .map_err(|e| crate::localized!("打开远程目标文件失败: {e}", "Failed to open remote destination file: {e}"))?;
            let mut complete = false;
            while let Some(msg) = data_rx.recv().await {
                match msg {
                    crate::bus::PipeMsg::Data(b) => {
                        stream
                            .write_all(&b)
                            .await
                            .map_err(|e| crate::localized!("写入目标数据失败: {e}", "Failed to write destination data: {e}"))?;
                    }
                    crate::bus::PipeMsg::End => {
                        complete = true;
                        break;
                    }
                }
            }
            if !complete {
                return Err(crate::localized!("源端读取中断", "Source read interrupted"));
            }
            f.finalize_put_stream(stream)
                .await
                .map_err(|e| crate::localized!("目标数据流收尾失败: {e}", "Failed to finish destination stream: {e}"))?;
            Ok(())
        });
        if result.as_ref().is_err_and(|e: &String| e.starts_with("打开远程目标文件失败") || e.starts_with("Failed to open remote destination file")) && self.should_retry_as_gbk(remote) {
            self.switch_to_gbk();
            let retried = Box::pin(self.write_chunks(remote, data_rx, control_host, proxy)).await;
            self.restore_if_unresolved(&retried);
            return retried;
        }
        result
    }
}

impl FtpSession {
    pub async fn connect(site: &Site, proxy: Option<&Proxy>) -> Result<Self, String> {
        let conn = FtpConn::open(site, proxy).await?;
        Ok(Self {
            conn,
            decoder: make_decoder(&site.encoding),
            mlsd_supported: None,
            control_host: site.host.clone(),
            timezone_offset_minutes: site.timezone_offset_minutes,
            proxy: proxy.cloned(),
        })
    }

    pub async fn pwd(&mut self) -> Result<String, String> {
        self.conn.pwd().await
    }

    pub async fn mkdir(&mut self, path: &str) -> Result<(), String> {
        self.conn.mkdir(path).await
    }

    pub async fn delete(&mut self, path: &str) -> Result<(), String> {
        self.conn.delete(path).await
    }

    pub async fn rename(&mut self, from: &str, to: &str) -> Result<(), String> {
        self.conn.rename(from, to).await
    }

    pub async fn size(&mut self, path: &str) -> Option<u64> {
        self.conn.size(path).await
    }

    pub async fn list(&mut self, path: &str) -> Result<Vec<Entry>, String> {
        self.list_with_path(path).await.map(|(_, entries)| entries)
    }

    /// Change directory for both FTP/FTPS, then return the server's canonical PWD.
    /// Listing the current directory avoids applying a relative path twice.
    pub async fn list_with_path(&mut self, path: &str) -> Result<(String, Vec<Entry>), String> {
        self.conn.cwd(path).await?;
        let canonical = self.conn.pwd().await?;
        let mlsd = match self.mlsd_supported {
            Some(b) => b,
            None => {
                let b = self.conn.feat_mlst().await;
                self.mlsd_supported = Some(b);
                b
            }
        };
        let raw: Vec<u8> = match &self.conn.stream {
            FtpStream::Plain(_) => {
                let raw = self.conn.raw_lines(&self.control_host.clone(), self.proxy.as_ref(), None, mlsd).await?;
                self.conn.detect_from_listing(&raw);
                raw
            }
            FtpStream::Tls(_) => self.conn.string_lines(None, mlsd).await?.join("\n").into_bytes(),
        };
        let entries = crate::session::list_parse::parse_dir_listing_with_timezone(
            &raw, self.decoder.as_ref(), self.timezone_offset_minutes,
        );
        Ok((canonical, entries))
    }

    pub async fn download_file(&mut self, remote: &str, local: &Path, id: u64, total: u64, base: u64, event_tx: &Sender<UiEvent>) -> Result<(), String> {
        let (host, proxy) = (self.control_host.clone(), self.proxy.clone());
        self.conn.download_file(remote, local, id, total, base, event_tx, &host, proxy.as_ref()).await
    }

    pub async fn upload_file(&mut self, local: &Path, remote: &str, id: u64, base: u64, event_tx: &Sender<UiEvent>) -> Result<(), String> {
        let (host, proxy) = (self.control_host.clone(), self.proxy.clone());
        self.conn.upload_file(local, remote, id, base, event_tx, &host, proxy.as_ref()).await
    }

    pub async fn read_chunks(
        &mut self,
        remote: &str,
        id: u64,
        base: u64,
        data_tx: tokio::sync::mpsc::Sender<crate::bus::PipeMsg>,
        event_tx: &Sender<UiEvent>,
    ) -> Result<(), String> {
        let (host, proxy) = (self.control_host.clone(), self.proxy.clone());
        self.conn.read_chunks(remote, id, base, data_tx, event_tx, &host, proxy.as_ref()).await
    }

    pub async fn write_chunks(
        &mut self,
        remote: &str,
        data_rx: tokio::sync::mpsc::Receiver<crate::bus::PipeMsg>,
    ) -> Result<(), String> {
        let (host, proxy) = (self.control_host.clone(), self.proxy.clone());
        self.conn.write_chunks(remote, data_rx, &host, proxy.as_ref()).await
    }
}

/// SIZE 回复形如 "213 <size>"（响应体含状态行）
fn parse_size_reply(body: &[u8]) -> Option<u64> {
    String::from_utf8_lossy(body).split_whitespace().last()?.parse::<u64>().ok()
}

fn parse_pasv(body: &str) -> Option<(String, u16)> {
    let start = body.find('(')?;
    let end = body[start..].find(')')? + start;
    let nums: Vec<u16> = body[start + 1..end]
        .split(',')
        .map(|n| n.trim().parse().ok())
        .collect::<Option<Vec<_>>>()?;
    if nums.len() != 6 {
        return None;
    }
    let ip = format!("{}.{}.{}.{}", nums[0], nums[1], nums[2], nums[3]);
    let port = nums[4] as u16 * 256 + nums[5] as u16;
    Some((ip, port))
}

fn pick_data_ip(pasv_ip: &str, control_host: &str) -> String {
    // 0.0.0.0 或（私有地址且控制主机是不同的 IP 字面量）→ 用控制主机（NAT 场景）
    if pasv_ip == "0.0.0.0" {
        return control_host.to_string();
    }
    if is_private_ip(pasv_ip) && parse_ipv4(control_host).is_some() && pasv_ip != control_host {
        return control_host.to_string();
    }
    pasv_ip.to_string()
}

fn parse_ipv4(s: &str) -> Option<[u8; 4]> {
    let parts: Vec<u8> = s
        .split('.')
        .map(|p| p.parse().ok())
        .collect::<Option<Vec<_>>>()?;
    if parts.len() != 4 {
        return None;
    }
    Some([parts[0], parts[1], parts[2], parts[3]])
}

fn is_private_ip(ip: &str) -> bool {
    let Some(b) = parse_ipv4(ip) else { return false };
    b[0] == 10 || (b[0] == 172 && (16..=31).contains(&b[1])) || (b[0] == 192 && b[1] == 168) || b[0] == 127
}

// ---------------------------------------------------------------------------
// 后台调度与队列
// ---------------------------------------------------------------------------

pub async fn run_backend(mut cmd_rx: UnboundedReceiver<UiCmd>, event_tx: Sender<UiEvent>) {
    let mut session_tx: Option<UnboundedSender<SessionCmd>> = None;
    let mut transfer_tx: Option<UnboundedSender<TransferTask>> = None;

    while let Some(cmd) = cmd_rx.recv().await {
        match cmd {
            UiCmd::Connect { site, proxy } => {
                let (stx, srx) = unbounded_channel();
                tokio::spawn(with_ftp_events(
                    event_tx.clone(),
                    None,
                    run_session(srx, event_tx.clone(), site.clone(), proxy.clone()),
                ));
                let (ttx, trx) = unbounded_channel();
                tokio::spawn(with_ftp_events(
                    event_tx.clone(),
                    None,
                    run_transfers(trx, event_tx.clone(), site, proxy),
                ));
                session_tx = Some(stx);
                transfer_tx = Some(ttx);
            }
            UiCmd::Disconnect => {
                session_tx = None;
                transfer_tx = None;
                let _ = event_tx.send(UiEvent::Disconnected);
            }
            UiCmd::LocalList { path } => {
                let tx = event_tx.clone();
                tokio::task::spawn_blocking(move || {
                    let entries = list_local(&path);
                    let _ = tx.send(UiEvent::LocalList { path, entries });
                });
            }
            UiCmd::LocalMkdir { path } => {
                let tx = event_tx.clone();
                // 必须等文件操作真正完成，否则紧随其后的 LocalList 可能先列出旧内容
                let _ = tokio::task::spawn_blocking(move || {
                    if let Err(e) = std::fs::create_dir_all(&path) {
                        let _ = tx.send(UiEvent::Notify {
                            level: crate::bus::Level::Error,
                            text: crate::localized!("创建目录失败: {e}", "Failed to create directory: {e}"),
                        });
                    }
                }).await;
            }
            UiCmd::LocalDelete { paths } => {
                let tx = event_tx.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    for p in paths {
                        let r = if p.is_dir() { std::fs::remove_dir_all(&p) } else { std::fs::remove_file(&p) };
                        if let Err(e) = r {
                            let _ = tx.send(UiEvent::Notify {
                                level: crate::bus::Level::Error,
                                text: crate::localized!("删除失败: {e}", "Deletion failed: {e}"),
                            });
                        }
                    }
                }).await;
            }
            UiCmd::LocalRename { from, to } => {
                let tx = event_tx.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    if let Err(e) = std::fs::rename(&from, &to) {
                        let _ = tx.send(UiEvent::Notify {
                            level: crate::bus::Level::Error,
                            text: crate::localized!("重命名失败: {e}", "Rename failed: {e}"),
                        });
                    }
                }).await;
            }
            UiCmd::RemoteList { path } => {
                if let Some(stx) = &session_tx {
                    let _ = stx.send(SessionCmd::List { path });
                }
            }
            UiCmd::RemoteMkdir { path } => {
                if let Some(stx) = &session_tx {
                    let _ = stx.send(SessionCmd::Mkdir { path });
                }
            }
            UiCmd::RemoteDelete { paths } => {
                if let Some(stx) = &session_tx {
                    let _ = stx.send(SessionCmd::Delete { paths });
                }
            }
            UiCmd::RemoteRename { from, to } => {
                if let Some(stx) = &session_tx {
                    let _ = stx.send(SessionCmd::Rename { from, to });
                }
            }
            UiCmd::Enqueue { task } => {
                if let Some(ttx) = &transfer_tx {
                    let _ = ttx.send(task);
                } else {
                    let _ = event_tx.send(UiEvent::Notify {
                        level: crate::bus::Level::Warn,
                        text: crate::localized!("未连接站点，无法传输", "Cannot transfer: no site is connected"),
                    });
                }
            }
            UiCmd::RelayEnqueue { task } => {
                let tx = event_tx.clone();
                tokio::spawn(crate::session::relay::run_relay(task, tx));
            }
        }
    }
}

#[derive(Debug)]
enum SessionCmd {
    List { path: String },
    Mkdir { path: String },
    Delete { paths: Vec<String> },
    Rename { from: String, to: String },
}

async fn run_session(
    mut cmd_rx: UnboundedReceiver<SessionCmd>,
    event_tx: Sender<UiEvent>,
    site: Site,
    proxy: Option<Proxy>,
) {
    let mut session = match RemoteSession::open(&site, proxy.as_ref()).await {
        Ok(s) => s,
        Err(e) => {
            let _ = event_tx.send(UiEvent::Notify {
                level: crate::bus::Level::Error,
                text: e,
            });
            return;
        }
    };
    let _ = event_tx.send(UiEvent::Connected);

    // Capture the login directory before CWD: a failed listing can still change
    // the server's cwd, so fallback must explicitly restore the original directory.
    let default_path = session.pwd().await.ok();
    let initial = site.remote_path.as_deref().map(str::trim).filter(|p| !p.is_empty());
    let target = initial.or(default_path.as_deref());
    if let Some(target) = target {
        match session.list_with_path(target).await {
            Ok((path, entries)) => {
                let _ = event_tx.send(UiEvent::RemoteList { path, entries });
            }
            Err(e) => {
                notify(&event_tx, crate::localized!("远程初始目录「{target}」不可用：{e}", "Initial remote directory \"{target}\" is unavailable: {e}"));
                if initial.is_some() {
                    if let Some(default_path) = default_path.as_deref() {
                        match session.list_with_path(default_path).await {
                            Ok((path, entries)) => {
                                let _ = event_tx.send(UiEvent::RemoteList { path, entries });
                            }
                            Err(e) => notify(&event_tx, crate::localized!("返回默认目录失败：{e}", "Failed to return to default directory: {e}")),
                        }
                    }
                }
            }
        }
    }

    while let Some(cmd) = cmd_rx.recv().await {
        match cmd {
            SessionCmd::List { path } => match session.list_with_path(&path).await {
                Ok((path, entries)) => {
                    let _ = event_tx.send(UiEvent::RemoteList { path, entries });
                }
                Err(e) => notify(&event_tx, e),
            },
            SessionCmd::Mkdir { path } => {
                if let Err(e) = session.mkdir(&path).await {
                    notify(&event_tx, e);
                }
            }
            SessionCmd::Delete { paths } => {
                for path in paths {
                    match session.delete(&path).await {
                        Ok(()) if matches!(&session, RemoteSession::Sftp(_)) => {
                            let _ = event_tx.send(UiEvent::Notify {
                                level: crate::bus::Level::Info,
                                text: crate::localized!(
                                    "已删除远程条目：{path}",
                                    "Deleted remote entry: {path}"
                                ),
                            });
                        }
                        Ok(()) => {}
                        Err(e) => notify(
                            &event_tx,
                            crate::localized!(
                                "无法删除远程条目「{path}」：{e}",
                                "Could not delete remote entry \"{path}\": {e}"
                            ),
                        ),
                    }
                }
            }
            SessionCmd::Rename { from, to } => {
                if let Err(e) = session.rename(&from, &to).await {
                    notify(&event_tx, e);
                }
            }
        }
    }
}

fn notify(event_tx: &Sender<UiEvent>, text: String) {
    let _ = event_tx.send(UiEvent::Notify {
        level: crate::bus::Level::Error,
        text,
    });
}

/// 传输 worker：独立连接，顺序执行队列任务；目录任务递归展开
async fn run_transfers(
    mut task_rx: UnboundedReceiver<TransferTask>,
    event_tx: Sender<UiEvent>,
    site: Site,
    proxy: Option<Proxy>,
) {
    let mut session: Option<RemoteSession> = None;
    while let Some(task) = task_rx.recv().await {
        let result = cancellable(task.id, async {
            if session.is_none() {
                match RemoteSession::open(&site, proxy.as_ref()).await {
                    Ok(s) => session = Some(s),
                    Err(e) => {
                        notify(&event_tx, e);
                        return Err(crate::localized!("无法建立传输连接", "Unable to establish transfer connection"));
                    }
                }
            }
            exec_task(session.as_mut().unwrap(), &task, &event_tx).await
        }).await;
        take_cancelled(task.id);
        if result.is_err() {
            session = None; // Cancelled protocol operations cannot safely reuse their connection.
        }
        let _ = event_tx.send(UiEvent::TransferFinished {
            id: task.id,
            ok: result.is_ok(),
            error: result.err(),
        });
    }
}

/// 执行单个传输任务（文件或目录递归）
async fn exec_task(session: &mut RemoteSession, task: &TransferTask, event_tx: &Sender<UiEvent>) -> Result<(), String> {
    if !task.is_dir {
        let size = match task.direction {
            crate::bus::Direction::Download => session.size(&task.remote_path).await.unwrap_or(0),
            crate::bus::Direction::Upload => std::fs::metadata(&task.local_path).map(|m| m.len()).unwrap_or(0),
            crate::bus::Direction::Relay => 0,
        };
        let _ = event_tx.send(UiEvent::TransferStarted { id: task.id, size });
        match task.direction {
            crate::bus::Direction::Download => session
                .download_file(&task.remote_path, &task.local_path, task.id, size, 0, event_tx)
                .await,
            crate::bus::Direction::Upload => session
                .upload_file(&task.local_path, &task.remote_path, task.id, 0, event_tx)
                .await,
            crate::bus::Direction::Relay => Ok(()),
        }
    } else {
        match task.direction {
            crate::bus::Direction::Download => exec_download_dir(session, task, event_tx).await,
            crate::bus::Direction::Upload => exec_upload_dir(session, task, event_tx).await,
            crate::bus::Direction::Relay => Ok(()),
        }
    }
}

async fn exec_download_dir(session: &mut RemoteSession, task: &TransferTask, event_tx: &Sender<UiEvent>) -> Result<(), String> {
    let mut dirs: Vec<(String, PathBuf)> = Vec::new();
    let mut files: Vec<(String, PathBuf, u64)> = Vec::new();
    let mut queue: Vec<(String, PathBuf)> = vec![(task.remote_path.clone(), task.local_path.clone())];
    while let Some((rdir, ldir)) = queue.pop() {
        let entries = session.list(&rdir).await?;
        for e in &entries {
            let rpath = remote_join(&rdir, &e.name);
            let lpath = ldir.join(&e.name);
            if e.is_dir {
                dirs.push((rpath.clone(), lpath.clone()));
                queue.push((rpath, lpath));
            } else if e.is_symlink {
                continue; // 跳过远程符号链接，避免死循环
            } else {
                files.push((rpath, lpath, e.size));
            }
        }
    }
    let total: u64 = files.iter().map(|(_, _, s)| *s).sum();
    let _ = event_tx.send(UiEvent::TransferStarted { id: task.id, size: total });
    std::fs::create_dir_all(&task.local_path)
        .map_err(|e| crate::localized!("创建本地目录失败: {e}", "Failed to create local directory: {e}"))?;
    for (_, ldir) in &dirs {
        std::fs::create_dir_all(ldir).map_err(|e| crate::localized!("创建本地目录失败: {e}", "Failed to create local directory: {e}"))?;
    }
    let mut base: u64 = 0;
    for (rpath, lpath, size) in &files {
        session
            .download_file(rpath, lpath, task.id, *size, base, event_tx)
            .await?;
        base += size;
    }
    Ok(())
}

async fn exec_upload_dir(session: &mut RemoteSession, task: &TransferTask, event_tx: &Sender<UiEvent>) -> Result<(), String> {
    let mut dirs: Vec<(PathBuf, String)> = Vec::new();
    let mut files: Vec<(PathBuf, String, u64)> = Vec::new();
    walk_local(&task.local_path, &task.remote_path, &mut dirs, &mut files)?;
    let total: u64 = files.iter().map(|(_, _, s)| *s).sum();
    let _ = event_tx.send(UiEvent::TransferStarted { id: task.id, size: total });
    let _ = session.mkdir(&task.remote_path).await; // 已存在时忽略错误
    for (_, rdir) in &dirs {
        let _ = session.mkdir(rdir).await; // 已存在时忽略错误
    }
    let mut base: u64 = 0;
    for (lpath, rpath, size) in &files {
        session
            .upload_file(lpath, rpath, task.id, base, event_tx)
            .await?;
        base += size;
    }
    Ok(())
}

fn walk_local(
    ldir: &Path,
    rdir: &str,
    dirs: &mut Vec<(PathBuf, String)>,
    files: &mut Vec<(PathBuf, String, u64)>,
) -> Result<(), String> {
    let rd = std::fs::read_dir(ldir).map_err(|e| crate::localized!("读取本地目录失败: {e}", "Failed to read local directory: {e}"))?;
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let md = entry.metadata().ok();
        let is_dir = md.as_ref().map(|m| m.is_dir()).unwrap_or(false);
        let size = md.as_ref().map(|m| m.len()).unwrap_or(0);
        let lpath = ldir.join(&name);
        let rpath = remote_join(rdir, &name);
        if is_dir {
            dirs.push((lpath.clone(), rpath.clone()));
            walk_local(&lpath, &rpath, dirs, files)?;
        } else {
            files.push((lpath, rpath, size));
        }
    }
    Ok(())
}

/// Run one task with cancellation covering connection setup, listing and data I/O.
/// Callers must discard any borrowed session after an error: a dropped FTP
/// operation may leave unread replies on its control connection.
pub(super) async fn cancellable<T>(
    id: u64,
    operation: impl std::future::Future<Output = Result<T, String>>,
) -> Result<T, String> {
    // Subscribe before checking the flag, so a concurrent cancellation cannot
    // fall between the check and registration of the wake-up notification.
    let mut changes = cancel_changes().subscribe();
    tokio::select! {
        biased;
        _ = async {
            loop {
                if take_cancelled(id) { return; }
                let _ = changes.changed().await;
            }
        } => Err(crate::localized!("已取消", "Cancelled")),
        result = operation => result,
    }
}

fn cancel_changes() -> &'static tokio::sync::watch::Sender<()> {
    static CHANGES: std::sync::OnceLock<tokio::sync::watch::Sender<()>> = std::sync::OnceLock::new();
    CHANGES.get_or_init(|| tokio::sync::watch::channel(()).0)
}

/// Mark a queued task as cancelled and wake active transfer workers.
pub fn mark_cancelled(id: u64) {
    let set = CANCEL_SET.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()));
    let _ = set.lock().map(|mut s| s.insert(id));
    cancel_changes().send_replace(());
}

pub fn take_cancelled(id: u64) -> bool {
    let set = CANCEL_SET.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()));
    set.lock().map(|mut s| s.remove(&id)).unwrap_or(false)
}

static CANCEL_SET: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<u64>>> =
    std::sync::OnceLock::new();

pub fn list_local(path: &Path) -> Vec<Entry> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(path) {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let md = entry.metadata().ok();
            let is_dir = md.as_ref().map(|m| m.is_dir()).unwrap_or(false);
            let size = md.as_ref().map(|m| m.len()).unwrap_or(0);
            let mtime = md
                .as_ref()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64);
            out.push(Entry {
                name,
                is_dir,
                size,
                mtime,
                is_symlink: false,
                perms: None,
            });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::{Direction, TransferTask};
    use std::sync::mpsc;

    fn test_site() -> Site {
        Site {
            id: 0,
            group_id: None,
            name: "本地测试".into(),
            host: "127.0.0.1".into(),
            port: 2121,
            protocol: "ftp".into(),
            username: Some("test".into()),
            password: Some("test".into()),
            encoding: "auto".into(),
            passive_mode: true,
            login_cmds: None,
            proxy_id: None,
            tls_accept_invalid: false,
            local_path: None,
            remote_path: None,
            account: None,
            notes: String::new(),
            login_type: "normal".into(),
            timezone_offset_minutes: None,
        }
    }

    async fn connect_test() -> FtpSession {
        FtpSession::connect(&test_site(), None).await.expect("连接失败")
    }

    #[test]
    fn path_encoding_detects_server_encoding_from_listing() {
        let (gbk, _, _) = encoding_rs::GBK.encode("项目名");
        let mut line = b"-rw-r--r-- 1 u g 1 Jan 01 12:00 ".to_vec();
        line.extend_from_slice(&gbk);
        assert_eq!(PathEncoding::from_listing(&line), Some(PathEncoding::Legacy(encoding_rs::GBK)));
        assert_eq!(PathEncoding::from_listing("drwxr-xr-x 中文名".as_bytes()), Some(PathEncoding::Utf8));
        // 纯 ASCII 列表无法区分编码
        assert_eq!(PathEncoding::from_listing(b"drwxr-xr-x mixed"), None);
    }

    #[test]
    fn path_encoding_sends_the_same_bytes_the_listing_returned() {
        let (gbk, _, _) = encoding_rs::GBK.encode("项目名");
        assert_eq!(PathEncoding::Legacy(encoding_rs::GBK).encode("/项目名"), [&b"/"[..], &gbk].concat());
        assert_eq!(PathEncoding::Auto.encode("/项目名"), "/项目名".as_bytes());
    }

    #[tokio::test]
    #[ignore = "需要本地 pyftpdlib 服务器"]
    async fn connect_list_pwd() {
        let mut s = connect_test().await;
        let cwd = s.pwd().await.unwrap();
        assert_eq!(cwd, "/");
        let entries = s.list(&cwd).await.unwrap();
        assert!(entries.iter().any(|e| e.name == "hello.txt" && e.size == 6));
        assert!(entries.iter().any(|e| e.name == "中文名字.txt" && !e.is_dir));
        assert!(entries.iter().any(|e| e.name == "sub" && e.is_dir));
        assert!(entries.iter().any(|e| e.name == "big.bin" && e.size == 512 * 1024));
    }

    #[tokio::test]
    #[ignore = "需要本地 pyftpdlib 服务器"]
    async fn mkdir_rename_delete_remote() {
        let mut s = connect_test().await;
        s.mkdir("/测试新建").await.unwrap();
        s.rename("/测试新建", "/测试改名").await.unwrap();
        let entries = s.list("/").await.unwrap();
        assert!(entries.iter().any(|e| e.name == "测试改名" && e.is_dir));
        s.delete("/测试改名").await.unwrap();
        let entries = s.list("/").await.unwrap();
        assert!(entries.iter().all(|e| e.name != "测试改名"));
    }

    #[tokio::test]
    #[ignore = "需要本地 pyftpdlib 服务器"]
    async fn download_upload_roundtrip() {
        let (event_tx, event_rx) = mpsc::channel::<UiEvent>();
        let mut s = connect_test().await;
        // 下载
        let local = std::env::temp_dir().join("fxp_dl_test.txt");
        let _ = std::fs::remove_file(&local);
        let task = TransferTask {
            id: 1,
            direction: Direction::Download,
            remote_path: "/hello.txt".into(),
            local_path: local.clone(),
            is_dir: false,
        };
        let size = s.size(&task.remote_path).await.unwrap();
        s.download_file(&task.remote_path, &task.local_path, 1, size, 0, &event_tx)
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&local).unwrap(), "hello\n");
        // 上传
        let src = std::env::temp_dir().join("fxp_ul_test.txt");
        std::fs::write(&src, "上传内容 ABC").unwrap();
        let task = TransferTask {
            id: 2,
            direction: Direction::Upload,
            remote_path: "/uploaded.txt".into(),
            local_path: src.clone(),
            is_dir: false,
        };
        s.upload_file(&task.local_path, &task.remote_path, 2, 0, &event_tx)
            .await
            .unwrap();
        // 下载回来比对
        let back = std::env::temp_dir().join("fxp_back_test.txt");
        let _ = std::fs::remove_file(&back);
        s.download_file("/uploaded.txt", &back, 3, 0, 0, &event_tx).await.unwrap();
        assert_eq!(std::fs::read_to_string(&back).unwrap(), "上传内容 ABC");
        let _ = s.delete("/uploaded.txt").await;
        drop(event_rx);
    }

    #[tokio::test]
    #[ignore = "需要本地 pyftpdlib 服务器"]
    async fn download_resume() {
        let (event_tx, _rx) = mpsc::channel::<UiEvent>();
        let mut s = connect_test().await;
        let local = std::env::temp_dir().join("fxp_resume_test.bin");
        let _ = std::fs::remove_file(&local);
        // 先完整下载
        let size = s.size("/big.bin").await.unwrap();
        s.download_file("/big.bin", &local, 9, size, 0, &event_tx).await.unwrap();
        assert_eq!(std::fs::metadata(&local).unwrap().len(), 512 * 1024);
        // 截断到 100KB 再"续传"
        let buf = std::fs::read(&local).unwrap();
        std::fs::write(&local, &buf[..100 * 1024]).unwrap();
        s.download_file("/big.bin", &local, 9, size, 0, &event_tx).await.unwrap();
        assert_eq!(std::fs::metadata(&local).unwrap().len(), 512 * 1024);
        let full = std::fs::read(&local).unwrap();
        assert_eq!(&full[..100 * 1024], &buf[..100 * 1024]);
    }

    #[tokio::test]
    #[ignore = "需要本地 pyftpdlib 服务器"]
    async fn recursive_dir_download() {
        let (event_tx, _rx) = mpsc::channel::<UiEvent>();
        let mut s = connect_test().await;
        let local_root = std::env::temp_dir().join("fxp_dir_test");
        let _ = std::fs::remove_dir_all(&local_root);
        let task = TransferTask {
            id: 20,
            direction: Direction::Download,
            remote_path: "/sub".into(),
            local_path: local_root.clone(),
            is_dir: true,
        };
        let mut rs = RemoteSession::Ftp(s);
        exec_task(&mut rs, &task, &event_tx).await.unwrap();
        let s = match &mut rs { RemoteSession::Ftp(s) => s, _ => unreachable!() };
        let _ = s;
        assert_eq!(
            std::fs::read_to_string(local_root.join("nested.txt")).unwrap(),
            "nested\n"
        );
        let _ = std::fs::remove_dir_all(&local_root);
    }

    #[tokio::test]
    #[ignore = "需要本地 pyftpdlib 服务器"]
    async fn recursive_dir_upload() {
        let (event_tx, _rx) = mpsc::channel::<UiEvent>();
        let mut s = connect_test().await;
        let src_root = std::env::temp_dir().join("fxp_up_dir");
        let _ = std::fs::remove_dir_all(&src_root);
        std::fs::create_dir_all(src_root.join("内层")).unwrap();
        std::fs::write(src_root.join("a.txt"), "A").unwrap();
        std::fs::write(src_root.join("内层").join("b.txt"), "B中文").unwrap();
        let task = TransferTask {
            id: 21,
            direction: Direction::Upload,
            remote_path: "/updir".into(),
            local_path: src_root.clone(),
            is_dir: true,
        };
        let mut rs = RemoteSession::Ftp(s);
        exec_task(&mut rs, &task, &event_tx).await.unwrap();
        let s = match &mut rs { RemoteSession::Ftp(s) => s, _ => unreachable!() };
        // 验证远端结构
        let entries = s.list("/updir").await.unwrap();
        assert!(entries.iter().any(|e| e.name == "a.txt"));
        assert!(entries.iter().any(|e| e.name == "内层" && e.is_dir));
        let inner = s.list("/updir/内层").await.unwrap();
        assert!(inner.iter().any(|e| e.name == "b.txt"));
        // 清理
        let _ = s.delete("/updir/内层/b.txt").await;
        let _ = s.delete("/updir/内层").await;
        let _ = s.delete("/updir/a.txt").await;
        let _ = s.delete("/updir").await;
        let _ = std::fs::remove_dir_all(&src_root);
    }

    #[tokio::test]
    #[ignore = "需要本地 pyftpdlib TLS 服务器 (端口 2122)"]
    async fn ftps_explicit_connect_list() {
        let mut site = test_site();
        site.host = "127.0.0.1".into();
        site.port = 2122;
        site.protocol = "ftps_explicit".into();
        site.tls_accept_invalid = true; // 自签名证书
        let mut s = FtpSession::connect(&site, None).await.expect("FTPS 连接失败");
        let cwd = s.pwd().await.unwrap();
        assert_eq!(cwd, "/");
        let entries = s.list(&cwd).await.expect("FTPS 列目录失败");
        assert!(entries.iter().any(|e| e.name == "hello.txt" && e.size == 6));
        // FTPS 传输：下载一个文件
        let (event_tx, _rx) = mpsc::channel::<UiEvent>();
        let local = std::env::temp_dir().join("fxp_ftps_test.txt");
        let _ = std::fs::remove_file(&local);
        let size = s.size("/hello.txt").await.unwrap();
        s.download_file("/hello.txt", &local, 99, size, 0, &event_tx)
            .await
            .expect("FTPS 下载失败");
        assert_eq!(std::fs::read_to_string(&local).unwrap(), "hello\n");
    }

    #[tokio::test]
    #[ignore = "需要本地 pyftpdlib 服务器 + mini_proxy SOCKS5 (1080)"]
    async fn proxy_socks5_connect() {
        let proxy = crate::store::Proxy {
            id: 0,
            name: "测试SOCKS5".into(),
            kind: "socks5".into(),
            host: "127.0.0.1".into(),
            port: 1080,
            username: None,
            password: None,
        };
        let mut s = FtpSession::connect(&test_site(), Some(&proxy))
            .await
            .expect("经 SOCKS5 代理连接失败");
        let entries = s.list("/").await.expect("代理列表失败");
        assert!(entries.iter().any(|e| e.name == "hello.txt"));
    }

    #[tokio::test]
    #[ignore = "需要本地 pyftpdlib 服务器 + mini_proxy SOCKS5 (1080, 账号/密码均为 test)"]
    async fn proxy_socks5_connect_auth() {
        let proxy = crate::store::Proxy {
            id: 0,
            name: "测试SOCKS5鉴权".into(),
            kind: "socks5".into(),
            host: "127.0.0.1".into(),
            port: 1080,
            username: Some("test".into()),
            password: Some("test".into()),
        };
        let mut s = FtpSession::connect(&test_site(), Some(&proxy))
            .await
            .expect("经带鉴权的 SOCKS5 代理连接失败");
        let entries = s.list("/").await.expect("代理列表失败");
        assert!(entries.iter().any(|e| e.name == "hello.txt"));
        let (event_tx, _rx) = mpsc::channel::<UiEvent>();
        let local = std::env::temp_dir().join("fxp_proxy_test.txt");
        let _ = std::fs::remove_file(&local);
        s.download_file("/hello.txt", &local, 99, 6, 0, &event_tx)
            .await
            .expect("代理下载失败");
        assert_eq!(std::fs::read_to_string(&local).unwrap(), "hello\n");
    }

    #[tokio::test]
    #[ignore = "需要本地 pyftpdlib 服务器 + mini_proxy HTTP CONNECT (8080)"]
    async fn proxy_http_connect() {
        let proxy = crate::store::Proxy {
            id: 0,
            name: "测试HTTP".into(),
            kind: "http".into(),
            host: "127.0.0.1".into(),
            port: 8080,
            username: None,
            password: None,
        };
        let mut s = FtpSession::connect(&test_site(), Some(&proxy))
            .await
            .expect("经 HTTP 代理连接失败");
        let entries = s.list("/").await.expect("代理列表失败");
        assert!(entries.iter().any(|e| e.name == "hello.txt"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "需要本地 pyftpdlib 服务器"]
    async fn backend_full_pipeline() {
        use std::time::Duration;

        let (cmd_tx, cmd_rx) = unbounded_channel::<UiCmd>();
        let (event_tx, event_rx) = mpsc::channel::<UiEvent>();
        tokio::spawn(run_backend(cmd_rx, event_tx));
        cmd_tx
            .send(UiCmd::Connect { site: test_site(), proxy: None })
            .unwrap();

        let mut saw_connected = false;
        let mut saw_list = false;
        // 登录过程中的每条 FTP 命令都会产生 FtpLog 事件，按超时而非事件数等待列表
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline && !saw_list {
            match event_rx.recv_timeout(Duration::from_millis(500)) {
                Ok(UiEvent::Connected) => saw_connected = true,
                Ok(UiEvent::RemoteList { path, entries }) => {
                    assert_eq!(path, "/");
                    assert!(entries.iter().any(|e| e.name == "hello.txt"));
                    saw_list = true;
                }
                Ok(UiEvent::Notify { text, .. }) => panic!("通知: {text}"),
                Ok(_) => {}
                Err(_) => {}
            }
        }
        assert!(saw_connected && saw_list);

        let local = std::env::temp_dir().join("fxp_pipeline_test.txt");
        let _ = std::fs::remove_file(&local);
        cmd_tx
            .send(UiCmd::Enqueue {
                task: TransferTask {
                    id: 100,
                    direction: Direction::Download,
                    remote_path: "/hello.txt".into(),
                    local_path: local.clone(),
                    is_dir: false,
                },
            })
            .unwrap();
        let mut finished_ok = false;
        for _ in 0..40 {
            match event_rx.recv_timeout(Duration::from_millis(500)) {
                Ok(UiEvent::TransferFinished { id, ok, .. }) => {
                    assert_eq!(id, 100);
                    finished_ok = ok;
                    break;
                }
                Ok(_) => {}
                Err(_) => panic!("等待传输完成超时"),
            }
        }
        assert!(finished_ok);
        assert_eq!(std::fs::read_to_string(&local).unwrap(), "hello\n");
        drop(cmd_tx);
    }
}

#[cfg(test)]
#[path = "ftp_regression_tests.rs"]
mod regression_tests;
