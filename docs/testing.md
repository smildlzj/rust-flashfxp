# 测试规范

## 目的

说明 Rust 与前端测试的运行方式、本地集成测试服务器的搭建，以及 DEV 模式 UI 自动化驱动的完整命令清单与时序经验。

## Rust 测试

```bash
cargo test --lib                  # 单元测试（list_parse 解析器 / store 存储 / 代理握手等，默认不跑集成测试）
cargo test --lib -- --ignored     # 集成测试（需先起本地测试服务器，见下）
cargo test --lib <测试名>          # 单跑一个测试；被 #[ignore] 的加 -- --ignored
```

## 自动回归覆盖

- `src/session/sftp_delete_tests.rs`：内存流上的真实 SFTP 请求与临时文件系统，覆盖非空目录递归删除、隐藏文件、空子目录、符号链接不跟随、浏览目录不变与失败子项路径；另覆盖服务器挂起 SFTP READ/WRITE 回复时中止传输；无需监听端口或访问真实站点。

- `src/session/ftp_regression_tests.rs`：自建 127.0.0.1 随机端口 FTP 服务，无需预先启动服务器，不读用户数据库。覆盖 ACCT 认证分支、相对初始目录刷新和独立连接下载、列表失败恢复登录目录，以及进行中下载/上传、连接阶段和互传连接的取消、等待任务跳过连接、取消后下一项重连。下载文件在系统临时目录内创建并清理。
- `ui/tests/file-pane-context.test.mjs`：执行真实 FilePane 右键与指针回调，覆盖显式右键目标、多选拖动、未选中项下载、完整源路径，以及同栏、断线、Escape 取消和普通点击不触发传输。
- `ui/tests/language-switch.test.mjs`：还覆盖进行中任务右键/行内取消、工具栏仅中止当前任务且不影响等待/恢复任务；覆盖语言切换后的选择目标、双栏键盘选择与传输、目录选择成功与取消，以及连接状态变化后的系统拖入、坐标换算和落点限制。
- `src-tauri/src/lib.rs` 的 `drop_transfer_tests`：使用临时目录和文件，验证上传源类型识别与缺失路径错误。
- `ui/tests/site-connection.test.mjs`：覆盖保存凭证连接、临时凭证不写库、取消不连接、匿名登录、站点不存在。
- `#[ignore]` 的协议集成测试仍依赖下列外部服务，默认单测命令不会运行这些测试。

## 本地测试服务器（按需启动）

```bash
python3 -m pyftpdlib -p 2121 -d /tmp/ftproot -u test -P test -w   # FTP
python3 /tmp/sftp_server.py                                       # SFTP stub
python3 /tmp/mini_proxy.py                                        # SOCKS5:1080 + HTTP:8080，账号/密码 test/test
```

代理集成测试同时需要 FTP/SFTP 服务器与 `mini_proxy.py`：`src/session/ftp.rs` 的 `proxy_socks5_connect`、`proxy_socks5_connect_auth`、`proxy_http_connect` 覆盖无鉴权 / 账号密码鉴权的 SOCKS5、HTTP CONNECT，并验证列目录与下载的数据连接同样经代理建立；`src/session/sftp.rs` 的 `sftp_connect_via_socks5_proxy` 覆盖经代理建立 SSH 连接、列目录与下载。集成测试依赖 `/tmp/ftproot` 下的夹具：`hello.txt`（内容 `hello`）、`中文名字.txt`、`big.bin`（512KB）、`sub/nested.txt`（内容 `nested`）。集成测试需串行执行（`--test-threads=1`），否则多个用例会同时挤占同一个本地服务器。

## 前端测试

```bash
npm --prefix ui run test   # node --experimental-vm-modules --test tests/*.test.mjs
```

## UI 自动化驱动（仅 DEV）

仅 `import.meta.env.DEV` 生效。起 `/tmp/fx_cmd_server.py` 后，前端每 400ms 轮询 `http://127.0.0.1:5199/cmd`；往 `/tmp/fx_cmd.txt` 写命令驱动界面，`state` 命令经 `/report` 端点回读结构化界面状态到 `/tmp/fx_report.txt`。

常用命令：

| 命令 | 用途 |
|---|---|
| `quickfill:host:port:user:pass` | 填快速连接栏 |
| `connect` | 连接 |
| `site:<id>` | 切换站点 |
| `open:site\|proxy\|relay\|options\|about\|prompt\|queue` | 打开各对话框 |
| `close` | 关闭对话框 |
| `menu:<名>` / `menuitem:<label>` | 菜单操作 |
| `tool:<title>` | 工具栏按钮 |
| `click:<按钮文字>` | 按文字点击按钮 |
| `enqueue:download\|upload:文件名[:dir]` | 入队传输 |
| `tab:log\|queue\|both` | 底部标签切换 |
| `nav:<本地路径>` / `rnav:<远端路径>` | 目录导航 |
| `sel:local\|remote:<行>` | 选中行 |
| `act:local\|remote:<动作>` | 面板动作 |
| `sync:on\|off` | 同步浏览开关 |
| `compare` | 目录比较 |
| `state` | 回读结构化界面状态到 /tmp/fx_report.txt |
| `reset` / `reload` | 重置/重载 |

时序经验：

- 命令间隔 ≥1.5s；quickfill 后等 ≥3s（连接 + 自动列目录）。
- 截图：`swift /tmp/winid.swift` 取窗口 ID → `screencapture -l <id>`（失败则全屏截图 + `sips` 裁剪）。

## 关联文档

- [开发指南](./development.md)
- [架构总览](./architecture/overview.md)
