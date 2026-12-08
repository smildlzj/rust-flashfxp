# 文件浏览交互（0.1.5）

## 原版资料与取舍

2026-12-08 调研 FlashFXP 在线帮助、帮助文件镜像和版本历史。在线帮助主要标注 2017-01-24；帮助文件镜像为 4.4（2013）。本次没有 Windows 原版实测。

- [快捷键表](https://documentation.help/FlashFXP/shortcut_keys.htm)：Ctrl+A 全选、Ctrl+I 反选、Ctrl+T 传输、F2 重命名、Insert 新建目录。空格是标记列表操作，不等于普通选择。
- [本地文件右键帮助](https://www.flashfxp.com/webhelp/Topics/file-list-local-browser.htm)：确认 F2、Insert、F5、Ctrl+V、Ctrl+E 的入口。
- [帮助文件](https://documentation.help/FlashFXP/documentation.pdf)，Interaction / File Browser：支持面板之间及外部资源管理器拖入远端；本地图标支持系统实际图标与通用 shell 图标。
- [版本历史镜像](https://www.afterdawn.com/software/version_history.cfm/flashfxp)：有本地浏览下拉框及本地 folder select dialog 的独立记录。找到控件存在的证据，但不能仅由版本记录证明主地址栏箭头与目录对话框是同一入口。因此保留历史下拉，另加明确的系统目录选择按钮。

本项目延续 Tauri / React / lucide 风格：目录为黄色文件夹，文档、代码、压缩包、图片、音频、视频按扩展名区别，其他文件回退通用文件图标。不复刻 Windows 应用关联图标。原版标记列表和掩码选择不属于本轮新增功能。

## 实现

- 本地地址栏：可输入路径、从历史导航，或点击文件夹按钮打开原生目录对话框。取消保持原目录；失败在状态条提示。
- 列表快捷键仅在文件列表获得焦点且没有弹窗/右键菜单时生效。Ctrl+A / Cmd+A 全选、Ctrl+I / Cmd+I 反选、Ctrl+T / Cmd+T 传输；方向键与 Home/End 定位，Shift 扩展选择；F2 重命名、Insert 新建目录。保留 F7 新建目录兼容入口，作用于活动面板。
- 栏间拖动采用指针捕获，不依赖 HTML5 拖放（Tauri 原生处理器会拦截 Windows WebView2 的 HTML5 拖放）。拖动已选中项目传输整组，未选中项目仅传输该项；只接受另一面板，至少移动 5 CSS 像素；Escape / 丢失捕获取消；落点高亮。
- 拖动开始时记录源绝对路径和目录类型。上传使用原本地源路径，下载使用原远程源路径；目标是另一面板当前目录。
- 原生系统拖入按物理坐标除以 devicePixelRatio 命中面板，仅远端文件面板接收。监听器通过 ref 读取当前窗口的最新连接和操作函数，避免首次渲染的闭包阻止后续连接的上传。
- 上传入队前由 Rust 对真实源路径读取 metadata，识别目录并拒绝不存在的路径和特殊文件；之后才写持久队列。入队失败显示失败状态，避免一直等待。

## 验证与边界

前端行为回归覆盖双栏快捷键、输入框保护、原生目录选择取消/成功、连接后系统拖入、Retina 坐标、完整源路径、错误落点、断线、批量拖动、未选中项和 Escape 取消。Rust 测试用临时文件验证目录、文件及缺失路径。

前端 64 项通过，生产构建通过；Tauri 14 项通过；核心库 33 项通过、15 项外部服务测试按配置忽略。绑定本机端口的测试在沙箱外重跑通过，未操作真实站点或用户数据库。

桌面自动审批拒绝操作 Rust Flash Ftp，未完成真实窗口点击、系统文件拖入和截图验收；Windows/Linux 原生行为未实测。未重打安装包。
