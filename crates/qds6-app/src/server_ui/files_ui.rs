//! 功能：原生目录导航、当前目录详情、多选拖放和串行传输；时间：2026-11-11；作者：lq。

use super::*;
// 功能：双列表目录导航与详情展示；时间：2026-11-12；作者：lq。
mod explorer;
// 功能：远程右键菜单的创建、重命名与权限弹窗；时间：2026-12-10；作者：lq。
mod operations;
// 功能：隐藏本地时切换远程目录树与详情布局；时间：2026-11-12；作者：lq。
mod remote_tree;
use explorer::{local_owner, local_permissions};
// 功能：接收 Finder 等系统文件管理器的原生路径负载；时间：2026-11-24；作者：lq。
use gpui_kit::ExternalPaths;
// 功能：真实 SFTP 隐藏目录和原生侧栏布局专项回归；时间：2026-11-11；作者：lq。
#[cfg(feature = "ui-tests")]
pub(super) mod smoke;
use gpui_kit::component::{
    menu::{DropdownMenu, PopupMenuItem},
    resizable::h_resizable,
};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::Path,
    time::Duration,
};

/// 功能：传输方向及浏览状态分离，避免两侧路径互相覆盖；时间：2026-11-12；作者：lq。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FileSide {
    Local,
    Remote,
}
impl FileSide {
    /// 功能：提供稳定的原生控件标识；时间：2026-11-11；作者：lq。
    fn id(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Remote => "remote",
        }
    }
}

/// 功能：后台读取当前目录并保留各侧独立路径、选择与滚动状态；时间：2026-11-12；作者：lq。
pub(super) struct FileBrowser {
    // 功能：多选范围始终限定当前可见层级；时间：2026-11-12；作者：lq。
    current: PathBuf,
    selection: BTreeSet<PathBuf>,
    anchor: Option<PathBuf>,
    focus: FocusHandle,
    scroll: UniformListScrollHandle,
    // 功能：每侧独立保存详情横向滚动位置；时间：2026-11-12；作者：lq。
    horizontal: ScrollHandle,
    pub(super) selected: Option<sftp::Entry>,
    entries: BTreeMap<PathBuf, Vec<sftp::Entry>>,
    loading: BTreeSet<PathBuf>,
    errors: BTreeMap<PathBuf, String>,
    generation: u64,
}
impl FileBrowser {
    /// 功能：统计隐藏项，避免把 /root 等主目录因过滤而误报为空；时间：2026-11-11；作者：lq。
    fn hidden_count(&self, path: &Path) -> usize {
        self.entries
            .get(path)
            .into_iter()
            .flatten()
            .filter(|entry| entry.name.starts_with('.'))
            .count()
    }

    /// 功能：未加载、失败、隐藏过滤与真正空目录使用不同提示；时间：2026-11-11；作者：lq。
    fn empty_hint(&self, path: &Path, show_hidden: bool) -> String {
        if self.loading.contains(path) {
            "正在读取…".into()
        } else if self.errors.contains_key(path) {
            "读取失败 · 点击刷新重试".into()
        } else if self.entries.contains_key(path) {
            let hidden = self.hidden_count(path);
            if !show_hidden && hidden > 0 {
                format!("仅含 {hidden} 个隐藏项 · 勾选显示隐藏文件")
            } else {
                "空文件夹".into()
            }
        } else {
            "尚未读取 · 点击刷新".into()
        }
    }

    /// 功能：按钮和空白区拖放始终传入对侧当前目录；时间：2026-11-11；作者：lq。
    pub(super) fn destination(&self) -> PathBuf {
        self.current.clone()
    }
    /// 功能：收藏和终端定位仅使用已成功读取的当前目录；时间：2026-11-27；作者：lq。
    pub(super) fn loaded_directory(&self) -> Option<&str> {
        if !self.entries.contains_key(&self.current) {
            return None;
        }
        self.current
            .to_str()
            .filter(|path| path.starts_with('/') && !path.contains(char::is_control))
    }
    /// 功能：仅从当前目录解析选中项，避免跨目录缓存产生错误操作；时间：2026-11-12；作者：lq。
    fn entry(&self, path: &Path) -> Option<sftp::Entry> {
        self.entries
            .get(&self.current)?
            .iter()
            .find(|entry| entry.path == path)
            .cloned()
    }
}

/// 功能：拖放负载携带所属会话和真实路径，跨会话或同侧拖动不产生操作；时间：2026-11-11；作者：lq。
#[derive(Clone)]
struct FileDrag {
    owner: EntityId,
    side: FileSide,
    entries: std::rc::Rc<std::cell::RefCell<Vec<sftp::Entry>>>,
}
impl Render for FileDrag {
    /// 功能：拖动预览明确展示方向和文件名；时间：2026-11-11；作者：lq。
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .px_3()
            .py_2()
            .gap_2()
            .bg(cx.theme().background)
            .border_1()
            .border_color(cx.theme().primary)
            .rounded_md()
            .child(
                Icon::new(if self.side == FileSide::Local {
                    UiIcon::Upload
                } else {
                    UiIcon::Download
                })
                .small(),
            )
            .child(if self.entries.borrow().len() == 1 {
                self.entries.borrow()[0].name.clone()
            } else {
                format!("{} 个项目", self.entries.borrow().len())
            })
    }
}

/// 功能：队列捕获不可变源与目标，切换选中项或目录不改变排队任务；时间：2026-11-11；作者：lq。
#[derive(Clone)]
struct TransferRequest {
    side: FileSide,
    source: PathBuf,
    target: PathBuf,
    // 功能：保存待重试目录任务的检查点，不影响初次传输；时间：2026-11-27；作者：lq。
    previous: Option<sftp::Transfer>,
}
impl TransferRequest {
    /// 功能：短状态文本保留方向与文件名；时间：2026-11-11；作者：lq。
    fn label(&self) -> String {
        format!(
            "{} {}",
            if self.side == FileSide::Local {
                "上传"
            } else {
                "下载"
            },
            self.source
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
        )
    }
}

/// 功能：每台服务器独立保存双列表、显示模式、订阅和传输队列；时间：2026-11-12；作者：lq。
pub(super) struct FilesUi {
    pub(super) local: FileBrowser,
    pub(super) remote: FileBrowser,
    // 功能：隐藏本地仅改变布局，保留浏览目录、选择和传输队列；时间：2026-12-10；作者：lq。
    show_local: bool,
    // 功能：远程树独立保留展开状态及目录缓存；时间：2026-11-12；作者：lq。
    remote_tree: remote_tree::RemoteDirectoryTree,
    queue: VecDeque<TransferRequest>,
    active: Option<TransferRequest>,
    history: VecDeque<String>,
    // 功能：失败任务保留源与目标，可从传输记录中单独重试；时间：2026-11-27；作者：lq。
    failed: VecDeque<TransferRequest>,
    // 功能：等待用户选择下载目录期间防止重复弹窗；时间：2026-12-10；作者：lq。
    download_picker_open: bool,
    // 功能：原生界面回归可模拟目录选择或取消；时间：2026-12-10；作者：lq。
    #[cfg(feature = "ui-tests")]
    download_picker_response: Option<Option<PathBuf>>,
    progress_task: Option<Task<()>>,
    subscriptions: Vec<Subscription>,
}
impl FilesUi {
    /// 功能：关闭保护覆盖目录读取和传输队列；时间：2026-11-11；作者：lq。
    pub(super) fn pending(&self) -> bool {
        self.active.is_some()
            || self.download_picker_open
            || !self.queue.is_empty()
            || !self.local.loading.is_empty()
            || !self.remote.loading.is_empty()
            || !self.remote_tree.loading.is_empty()
    }
    /// 功能：借用所需一侧的状态；时间：2026-11-11；作者：lq。
    fn browser(&self, side: FileSide) -> &FileBrowser {
        if side == FileSide::Local {
            &self.local
        } else {
            &self.remote
        }
    }
    /// 功能：只修改目标侧文件浏览状态；时间：2026-11-12；作者：lq。
    fn browser_mut(&mut self, side: FileSide) -> &mut FileBrowser {
        if side == FileSide::Local {
            &mut self.local
        } else {
            &mut self.remote
        }
    }
}

impl ServerWorkspace {
    /// 功能：空闲探测独立 SFTP 通道，暂时断网时退避重连并刷新当前目录；时间：2026-12-07；作者：lq。
    pub(crate) fn watch_sftp(
        &mut self,
        reconnect: qds6_services::ssh::Reconnect,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use qds6_services::ssh::{SshError, retry_delay};
        use std::time::Duration;

        if self.services.sftp.is_none() {
            self.services.sftp_notice = Some("SFTP 连接中断 · 正在自动恢复".into());
        }
        self.services.sftp_watch = Some(cx.spawn_in(window, async move |this, cx| {
            let mut attempt = 0;
            loop {
                let Ok(client) = this.update_in(cx, |this, _, _| this.services.sftp.clone()) else {
                    break;
                };
                if let Some(client) = client {
                    cx.background_executor().timer(Duration::from_secs(8)).await;
                    let Ok(idle) = this.update_in(cx, |this, _, _| {
                        !this.services.busy
                            && this
                                .services
                                .sftp
                                .as_ref()
                                .is_some_and(|current| Arc::ptr_eq(current, &client))
                    }) else {
                        break;
                    };
                    if !idle {
                        continue;
                    }
                    let probe = client.clone();
                    let lost = cx
                        .background_spawn(async move {
                            probe
                                .try_lock()
                                .is_ok_and(|client| client.connection_lost())
                        })
                        .await;
                    if lost {
                        let updated = this.update_in(cx, |this, _, cx| {
                            this.mark_sftp_disconnected(&client, cx);
                        });
                        // 功能：libssh2 析构会关闭通道，断线会话交给后台释放；时间：2026-12-07；作者：lq。
                        cx.background_spawn(async move { drop(client) }).detach();
                        if updated.is_err() {
                            break;
                        }
                    }
                    continue;
                }
                let delay = retry_delay(attempt);
                if this
                    .update_in(cx, |this, _, cx| {
                        this.services.sftp_notice =
                            Some(format!("SFTP 已断开 · {} 秒后自动重连", delay.as_secs()).into());
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
                cx.background_executor().timer(delay).await;
                let connect = reconnect.clone();
                let result = cx
                    .background_spawn(async move {
                        let (session, tunnel) = connect()?;
                        sftp::Client::open(session).map(|client| client.with_tunnel(tunnel))
                    })
                    .await;
                let Ok(continue_watching) = this.update_in(cx, |this, window, cx| {
                    match result {
                        Ok(client) => {
                            this.services.sftp = Some(Arc::new(Mutex::new(client)));
                            this.services.sftp_notice = None;
                            this.refresh_failed_tree_nodes(window, cx);
                            if !this.error {
                                this.status = "SFTP 已自动重连".into();
                            }
                            this.refresh_remote(window, cx);
                            this.start_next_transfer(window, cx);
                            attempt = 0;
                        }
                        Err(SshError::Network(_)) => attempt = attempt.saturating_add(1),
                        Err(error) => {
                            this.services.sftp_notice =
                                Some(format!("SFTP 自动重连已停止 · {error}").into());
                            cx.notify();
                            return false;
                        }
                    }
                    cx.notify();
                    true
                }) else {
                    break;
                };
                if !continue_watching {
                    break;
                }
            }
        }));
    }

    /// 功能：暂停等待队列并使旧会话目录请求失效，保留本地和远程现有路径；时间：2026-12-07；作者：lq。
    fn mark_sftp_disconnected(
        &mut self,
        source: &Arc<Mutex<sftp::Client>>,
        cx: &mut Context<Self>,
    ) {
        if self.services.sftp_watch.is_none()
            || !self
                .services
                .sftp
                .as_ref()
                .is_some_and(|client| Arc::ptr_eq(client, source))
        {
            return;
        }
        self.services.sftp = None;
        self.services.sftp_notice = Some("SFTP 连接中断 · 等待自动重连".into());
        self.services.files.remote.generation =
            self.services.files.remote.generation.wrapping_add(1);
        self.services.files.remote.loading.clear();
        self.services.files.remote_tree.loading.clear();
        cx.notify();
    }

    /// 功能：打开当前会话目录并复用已有路径校验；时间：2026-11-27；作者：lq。
    pub(super) fn open_remote_directory(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if path == self.services.files.remote.current {
            self.load_directory(FileSide::Remote, path, window, cx);
        } else {
            self.navigate_directory(FileSide::Remote, path, window, cx);
        }
    }

    /// 功能：准备安全引用的 cd 命令并聚焦对应终端，由用户粘贴执行；时间：2026-11-27；作者：lq。
    fn copy_terminal_directory(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.services.files.remote.loaded_directory() else {
            self.status = "请先打开有效的远程目录".into();
            cx.notify();
            return;
        };
        if let Some(terminal) = &self.terminal {
            cx.write_to_clipboard(ClipboardItem::new_string(format!(
                "cd '{}'",
                path.replace('\'', "'\\''")
            )));
            window.focus(&terminal.focus_handle(cx), cx);
            self.status = "已复制切换目录命令；在 Shell 提示符粘贴后按回车".into();
            self.error = false;
            cx.notify();
        }
    }

    /// 功能：初始化双列表，各自持有焦点、路径及滚动，默认同时显示本地和远程；时间：2026-11-12；作者：lq。
    pub(super) fn new_files_ui(_window: &mut Window, cx: &mut Context<Self>) -> FilesUi {
        let browser = || FileBrowser {
            current: PathBuf::new(),
            selection: BTreeSet::new(),
            anchor: None,
            focus: cx.focus_handle(),
            scroll: UniformListScrollHandle::new(),
            horizontal: ScrollHandle::new(),
            selected: None,
            entries: BTreeMap::new(),
            loading: BTreeSet::new(),
            errors: BTreeMap::new(),
            generation: 0,
        };
        FilesUi {
            local: browser(),
            remote: browser(),
            show_local: true,
            remote_tree: remote_tree::RemoteDirectoryTree::new(cx),
            queue: VecDeque::new(),
            active: None,
            history: VecDeque::new(),
            failed: VecDeque::new(),
            download_picker_open: false,
            #[cfg(feature = "ui-tests")]
            download_picker_response: None,
            progress_task: None,
            subscriptions: Vec::new(),
        }
    }

    /// 功能：隐藏过滤与刷新后同步有效选择；时间：2026-11-12；作者：lq。
    fn refresh_file_selection(&mut self, side: FileSide) {
        self.services
            .files
            .browser_mut(side)
            .prune_selection(self.services.show_hidden);
    }

    /// 功能：后台读取本地目录，不跟随符号链接并限制单目录数量；时间：2026-11-11；作者：lq。
    fn read_local(path: &Path) -> Result<Vec<sftp::Entry>, String> {
        let mut entries = Vec::new();
        for entry in std::fs::read_dir(path)
            .map_err(|_| "无法打开本地目录")?
            .take(20001)
        {
            let entry = entry.map_err(|_| "读取本地目录失败")?;
            let metadata = entry
                .path()
                .symlink_metadata()
                .map_err(|_| "无法读取本地属性")?;
            let name = entry
                .file_name()
                .to_str()
                .ok_or("本地目录含非 UTF-8 文件名")?
                .to_string();
            entries.push(sftp::Entry {
                path: entry.path(),
                name,
                size: metadata.len(),
                permissions: local_permissions(&metadata),
                modified: metadata
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|time| time.as_secs()),
                uid: local_owner(&metadata).0,
                gid: local_owner(&metadata).1,
                directory: metadata.is_dir(),
                symlink: metadata.is_symlink(),
            });
        }
        if entries.len() > 20000 {
            return Err("本地目录超过 20000 项".into());
        }
        entries.sort_by(|a, b| b.directory.cmp(&a.directory).then(a.name.cmp(&b.name)));
        Ok(entries)
    }

    /// 功能：目录任务与文件操作分槽，代次校验避免旧导航结果覆盖新路径；时间：2026-11-11；作者：lq。
    fn load_directory(
        &mut self,
        side: FileSide,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let client = self.services.sftp.clone();
        if side == FileSide::Remote && client.is_none() {
            return;
        }
        let browser = self.services.files.browser_mut(side);
        if !browser.loading.insert(path.clone()) {
            return;
        }
        let generation = browser.generation;
        let is_root = path == browser.current;
        let requested = path.clone();
        self.refresh_file_selection(side);
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    if side == FileSide::Local {
                        let canonical = if is_root {
                            std::fs::canonicalize(&path).map_err(|_| "本地目录不可用")?
                        } else {
                            path
                        };
                        Self::read_local(&canonical).map(|entries| (canonical, entries))
                    } else {
                        let client = client
                            .as_ref()
                            .ok_or("SFTP 未连接")?
                            .lock()
                            .map_err(|_| "SFTP 状态异常")?;
                        let canonical = if is_root {
                            client.canonical_directory(&path)?
                        } else {
                            path
                        };
                        client.list(&canonical).map(|entries| (canonical, entries))
                    }
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                let browser = this.services.files.browser_mut(side);
                if generation != browser.generation {
                    return;
                }
                browser.loading.remove(&requested);
                let is_current = is_root && browser.current == requested;
                let mut recovered_error = None;
                // 功能：成功读取后同步目录树缓存，文件列表缓存仍按导航代次管理；时间：2026-11-12；作者：lq。
                let mut refreshed_path = None;
                match result {
                    Ok((path, entries)) => {
                        if browser.entries.values().map(Vec::len).sum::<usize>()
                            - browser.entries.get(&path).map_or(0, Vec::len)
                            + entries.len()
                            > 100000
                        {
                            browser.errors.insert(
                                requested.clone(),
                                "目录缓存超过 100000 项，请切换目录".into(),
                            );
                        } else {
                            if is_current && browser.current != path {
                                browser.current = path.clone();
                            }
                            recovered_error = browser.errors.remove(&requested);
                            refreshed_path = Some(path.clone());
                            browser.entries.insert(path.clone(), entries);
                            browser.prune_selection(this.services.show_hidden);
                            if is_current {
                                let input = if side == FileSide::Local {
                                    &this.services.local_directory
                                } else {
                                    &this.services.remote_path
                                };
                                input.update(cx, |input, cx| {
                                    input.set_value(path.display().to_string(), window, cx)
                                });
                            }
                        }
                    }
                    Err(error) => {
                        browser.errors.insert(requested, error.clone());
                        this.status = error.into();
                        this.error = true;
                    }
                }
                // 功能：同一路径重试成功后清理对应旧错误，不覆盖其他文件操作的反馈；时间：2026-11-11；作者：lq。
                if recovered_error.as_deref() == Some(this.status.as_ref()) && this.error {
                    this.status = "服务器已连接 · 终端与文件互不阻塞".into();
                    this.error = false;
                }
                this.refresh_file_selection(side);
                if side == FileSide::Remote {
                    let files = &mut this.services.files;
                    if let Some(path) = refreshed_path
                        && let Some(entries) = files.remote.entries.get(&path)
                    {
                        files.remote_tree.cache(path, entries);
                    }
                    if is_current {
                        this.sync_remote_tree(window, cx);
                    } else if !this.services.files.show_local {
                        this.rebuild_remote_tree(false, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// 功能：地址变化时进入目录，同路径刷新保留有效选择；时间：2026-11-12；作者：lq。
    fn refresh_browser(&mut self, side: FileSide, window: &mut Window, cx: &mut Context<Self>) {
        let input = if side == FileSide::Local {
            &self.services.local_directory
        } else {
            &self.services.remote_path
        };
        let path = PathBuf::from(input.read(cx).value().as_str());
        if path.as_os_str().is_empty() {
            return;
        }
        if self.services.files.browser(side).current != path {
            self.navigate_directory(side, path, window, cx);
        } else {
            self.load_directory(side, path, window, cx);
        }
    }
    /// 功能：兼容编辑器和现有调用的远程刷新入口；时间：2026-11-11；作者：lq。
    pub(crate) fn refresh_remote(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.refresh_browser(FileSide::Remote, window, cx);
    }
    /// 功能：本地刷新不占用远程文件任务槽；时间：2026-11-11；作者：lq。
    pub(crate) fn refresh_local(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.refresh_browser(FileSide::Local, window, cx);
    }

    /// 功能：上传使用远程当前目录，下载先选择本地目录；时间：2026-12-10；作者：lq。
    fn transfer_selected(&mut self, side: FileSide, window: &mut Window, cx: &mut Context<Self>) {
        let entries = self
            .services
            .files
            .browser(side)
            .selected_entries(self.services.show_hidden);
        if side == FileSide::Local {
            let destination = self.services.files.remote.destination();
            self.enqueue_batch(side, entries, destination, window, cx);
        } else {
            self.choose_download_directory(entries, window, cx);
        }
    }

    /// 功能：从系统下载目录打开选择器，将确认的目录用于本次全部下载项；时间：2026-12-10；作者：lq。
    fn choose_download_directory(
        &mut self,
        entries: Vec<sftp::Entry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if entries.is_empty() || self.services.files.download_picker_open {
            return;
        }
        if self.services.sftp.is_none() {
            self.status = "SFTP 未连接".into();
            self.error = true;
            cx.notify();
            return;
        }

        self.services.files.download_picker_open = true;
        #[cfg(feature = "ui-tests")]
        let simulated = self.services.files.download_picker_response.take();

        #[cfg(any(target_os = "macos", target_os = "windows"))]
        let picker = rfd::AsyncFileDialog::new()
            .set_parent(window)
            .set_title("选择下载目录");
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("选择下载目录".into()),
        });
        let choose_directory = async move {
            #[cfg(feature = "ui-tests")]
            if let Some(directory) = simulated {
                return directory;
            }

            #[cfg(any(target_os = "macos", target_os = "windows"))]
            {
                let directory = directories::UserDirs::new()
                    .map(|dirs| dirs.download_dir().unwrap_or(dirs.home_dir()).to_path_buf())
                    .unwrap_or_else(std::env::temp_dir);
                picker
                    .set_directory(directory)
                    .pick_folder()
                    .await
                    .map(|folder| folder.path().to_path_buf())
            }
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            {
                match paths.await {
                    Ok(Ok(Some(paths))) => paths.into_iter().next(),
                    _ => None,
                }
            }
        };
        cx.spawn_in(window, async move |this, cx| {
            let directory = choose_directory.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.services.files.download_picker_open = false;
                if let Some(directory) = directory {
                    this.enqueue_batch(FileSide::Remote, entries, directory, window, cx);
                }
            });
        })
        .detach();
    }

    /// 功能：为无系统弹窗的原生回归窗口提供一次选目录结果；时间：2026-12-10；作者：lq。
    #[cfg(feature = "ui-tests")]
    pub(crate) fn simulate_download_directory(&mut self, directory: Option<PathBuf>) {
        self.services.files.download_picker_response = Some(directory);
    }

    /// 功能：系统拖入路径直接进入上传队列，文件属性与递归预检留在后台；时间：2026-11-24；作者：lq。
    fn enqueue_external_upload(
        &mut self,
        paths: &ExternalPaths,
        directory: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.services.sftp.is_none() {
            self.status = "SFTP 未连接".into();
            self.error = true;
        } else if !directory.is_absolute()
            || paths.0.is_empty()
            || paths
                .0
                .iter()
                .any(|path| !path.is_absolute() || path.file_name().is_none())
        {
            self.status = "请选择普通文件或文件夹，并拖入有效的远程目录".into();
            self.error = true;
        } else if self.services.files.queue.len() + paths.0.len() > 20000 {
            self.status = "批量传输超过队列容量（20000 项），请分批选择".into();
            self.error = true;
        } else {
            for path in &paths.0 {
                self.enqueue_request(
                    TransferRequest {
                        side: FileSide::Local,
                        source: path.clone(),
                        target: directory.join(path.file_name().unwrap()),
                        previous: None,
                    },
                    window,
                    cx,
                );
            }
        }
        cx.notify();
    }

    /// 功能：排队冻结路径，上传合并目录并覆盖同名文件，拒绝符号链接及重复任务；时间：2026-11-16；作者：lq。
    fn enqueue_transfer(
        &mut self,
        side: FileSide,
        entry: sftp::Entry,
        directory: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if entry.symlink || entry.path.file_name().is_none() {
            self.status = "符号链接不参与传输，请选择普通文件或文件夹".into();
            cx.notify();
            return;
        }
        let target = directory.join(entry.path.file_name().unwrap());
        let request = TransferRequest {
            side,
            source: entry.path,
            target,
            previous: None,
        };
        self.enqueue_request(request, window, cx);
    }

    /// 功能：内部和系统拖入共用去重、容量限制及串行调度；时间：2026-11-24；作者：lq。
    fn enqueue_request(
        &mut self,
        request: TransferRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let files = &mut self.services.files;
        if files.queue.len() >= 20000 {
            self.status = "传输队列已满（20000 项）".into();
        } else if files.active.iter().chain(files.queue.iter()).any(|item| {
            item.side == request.side
                && item.source == request.source
                && item.target == request.target
        }) {
            self.status = "该传输已在队列中".into();
        } else {
            files.failed.retain(|item| {
                item.side != request.side
                    || item.source != request.source
                    || item.target != request.target
            });
            files.queue.push_back(request);
            self.start_next_transfer(window, cx);
        }
        cx.notify();
    }

    /// 功能：串行执行传输，100ms 刷新真实字节进度；完成自动刷新目标树；时间：2026-11-11；作者：lq。
    pub(super) fn start_next_transfer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.services.busy || self.services.files.active.is_some() {
            return;
        }
        let Some(client) = self.services.sftp.clone() else {
            return;
        };
        let Some(request) = self.services.files.queue.pop_front() else {
            return;
        };
        self.services.busy = true;
        self.services.transfer = sftp::Transfer {
            published: request
                .previous
                .as_ref()
                .map(|value| value.published.clone())
                .unwrap_or_default(),
            ..Default::default()
        };
        let progress = self.services.transfer.clone();
        self.status = format!("{} → {}", request.label(), request.target.display()).into();
        self.error = false;
        self.services.files.active = Some(request.clone());
        self.services.files.progress_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;
                let running = this
                    .update(cx, |this, cx| {
                        cx.notify();
                        this.services.files.active.is_some()
                    })
                    .unwrap_or(false);
                if !running {
                    break;
                }
            }
        }));
        self.services.task = Some(cx.spawn_in(window, async move |this, cx| {
            let operation = request.clone();
            let source = client.clone();
            let (result, lost) = cx
                .background_spawn(async move {
                    let Ok(client) = client.lock() else {
                        return (Err("SFTP 状态异常".into()), false);
                    };
                    let result = if operation.side == FileSide::Local {
                        client.upload_path(&operation.source, &operation.target, &progress)
                    } else {
                        client.download_path(&operation.source, &operation.target, &progress)
                    };
                    // 功能：断线暂停排队项，已启动的写入保留失败记录和手动重试入口；时间：2026-12-07；作者：lq。
                    let lost = result.is_err() && client.connection_lost();
                    (result, lost)
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.services.busy = false;
                this.services.files.active = None;
                this.services.files.progress_task = None;
                if lost {
                    this.mark_sftp_disconnected(&source, cx);
                }
                let message = match result {
                    Ok(()) => format!(
                        "已完成 · {} → {}",
                        request.label(),
                        request.target.display()
                    ),
                    Err(error) => {
                        this.error = true;
                        let mut failed = request.clone();
                        failed.previous = Some(this.services.transfer.clone());
                        this.services.files.failed.retain(|item| {
                            item.source != failed.source
                                || item.target != failed.target
                                || item.side != failed.side
                        });
                        this.services.files.failed.push_front(failed);
                        this.services.files.failed.truncate(20);
                        format!(
                            "{}失败 → {} · {error}",
                            request.label(),
                            request.target.display()
                        )
                    }
                };
                this.status = message.clone().into();
                this.services.files.history.push_front(message);
                this.services.files.history.truncate(20);
                let side = if request.side == FileSide::Local {
                    FileSide::Remote
                } else {
                    FileSide::Local
                };
                // 功能：只刷新仍在查看的目标目录，避免批量完成时重复读取离开的目录；时间：2026-11-27；作者：lq。
                if let Some(parent) = request.target.parent()
                    && parent == this.services.files.browser(side).current
                    && this.services.files.queue.front().is_none_or(|item| {
                        item.side != request.side || item.target.parent() != Some(parent)
                    })
                {
                    this.load_directory(side, parent.into(), window, cx);
                }
                this.start_next_transfer(window, cx);
                cx.notify();
            });
            // 功能：传输失败触发重连时，避免在 UI 线程释放旧 SFTP 通道；时间：2026-12-07；作者：lq。
            cx.background_spawn(async move { drop(source) }).detach();
        }));
    }

    /// 功能：本地与远程各自提供目录导航、详情列表和批量传输工具栏；时间：2026-11-11；作者：lq。
    fn browser_panel(&self, side: FileSide, cx: &mut Context<Self>) -> AnyElement {
        let browser = self.services.files.browser(side);
        let owner = cx.entity().entity_id();
        let input = if side == FileSide::Local {
            &self.services.local_directory
        } else {
            &self.services.remote_path
        };
        let selected = format!(
            "{} 项 · 已选 {} 项 · 双击进入 / ⌘或Ctrl多选 / Shift连选",
            browser.visible_entries(self.services.show_hidden).len(),
            browser.selection.len()
        );
        let remote_target = self.services.files.remote.destination();
        let files = self.directory_list(side, cx);
        let drop_view = cx.entity();
        let directory = browser.destination();
        // 功能：分别冻结两类拖放的目标，目录切换不修改已排队任务；时间：2026-11-24；作者：lq。
        let external_directory = directory.clone();
        let external_view = cx.entity();
        let error = browser.errors.get(&browser.current).cloned();
        v_flex()
            .id(if side == FileSide::Local {
                "server-local-pane"
            } else {
                "server-remote-pane"
            })
            .test_support()
            .size_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .child(
                h_flex()
                    .px_2()
                    .h(px(32.))
                    .flex_shrink_0()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .child(if side == FileSide::Local {
                                "本地文件"
                            } else {
                                "远程文件"
                            }),
                    )
                    .when(side == FileSide::Local, |v| {
                        v.child(
                            Button::new("choose-local-directory")
                                .ghost()
                                .xsmall()
                                // 功能：目录选择使用紧凑图标，最小窗口也为上传按钮保留完整空间；时间：2026-11-12；作者：lq。
                                .icon(UiIcon::FolderOpen)
                                .tooltip("选择本地目录")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.choose_local_directory(window, cx)
                                })),
                        )
                    })
                    .child(div().flex_1())
                    .when(side == FileSide::Remote && self.terminal.is_some(), |v| {
                        v.child(
                            Button::new("file-directory-to-terminal")
                                .ghost()
                                .xsmall()
                                .icon(UiIcon::Terminal)
                                .tooltip("复制当前目录的 cd 命令并聚焦终端")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.copy_terminal_directory(window, cx)
                                })),
                        )
                    })
                    .child(
                        Button::new(SharedString::from(format!("select-all-{}", side.id())))
                            .ghost()
                            .xsmall()
                            .label("全选")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.select_all_files(side, window, cx);
                            })),
                    )
                    .child(
                        Button::new(if side == FileSide::Local {
                            "upload"
                        } else {
                            "download"
                        })
                        .xsmall()
                        .ghost()
                        .icon(if side == FileSide::Local {
                            UiIcon::Upload
                        } else {
                            UiIcon::Download
                        })
                        .label(if side == FileSide::Local {
                            "上传 →"
                        } else {
                            "← 下载…"
                        })
                        // 功能：提示上传同名规则与下载目录选择；时间：2026-12-10；作者：lq。
                        .tooltip(if side == FileSide::Local {
                            format!(
                                "上传到 {}；同名文件覆盖，文件夹合并",
                                remote_target.display()
                            )
                        } else {
                            "选择本地下载目录".into()
                        })
                        .disabled(browser.selection.is_empty())
                        .on_click(cx.listener(
                            move |this, _, window, cx| this.transfer_selected(side, window, cx),
                        )),
                    ),
            )
            .child(
                h_flex()
                    .px_2()
                    .pb_1()
                    .gap_1()
                    .flex_shrink_0()
                    .child(
                        Button::new(SharedString::from(format!(
                            "parent-directory-{}",
                            side.id()
                        )))
                        .xsmall()
                        .ghost()
                        .label("上级")
                        .disabled(browser.current.parent().is_none())
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                let parent = this
                                    .services
                                    .files
                                    .browser(side)
                                    .current
                                    .parent()
                                    .map(Path::to_path_buf);
                                if let Some(parent) = parent {
                                    let input = if side == FileSide::Local {
                                        &this.services.local_directory
                                    } else {
                                        &this.services.remote_path
                                    };
                                    input.update(cx, |input, cx| {
                                        input.set_value(parent.display().to_string(), window, cx)
                                    });
                                    this.refresh_browser(side, window, cx);
                                }
                            },
                        )),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(input).small().aria_label(
                                if side == FileSide::Local {
                                    "本地目录"
                                } else {
                                    "远程目录"
                                },
                            )),
                    )
                    .child(
                        Button::new(if side == FileSide::Local {
                            "local-refresh"
                        } else {
                            "remote-refresh"
                        })
                        .ghost()
                        .xsmall()
                        .icon(UiIcon::RefreshCw)
                        .tooltip("刷新目录 / 跳转路径")
                        .on_click(cx.listener(
                            move |this, _, window, cx| this.refresh_browser(side, window, cx),
                        )),
                    ),
            )
            .child(
                div()
                    .id(if side == FileSide::Local {
                        "local-files-drop"
                    } else {
                        "remote-files-drop"
                    })
                    .test_support()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .can_drop(move |data, _, _| {
                        (side == FileSide::Remote && data.is::<ExternalPaths>())
                            || data
                                .downcast_ref::<FileDrag>()
                                .is_some_and(|drag| drag.owner == owner && drag.side != side)
                    })
                    // 功能：系统拖入远程区时显示落点反馈，并复用原有上传进度与错误提示；时间：2026-11-24；作者：lq。
                    .drag_over::<ExternalPaths>(|style, _, _, cx| style.bg(cx.theme().accent))
                    .on_drop(move |paths: &ExternalPaths, window, cx| {
                        if side == FileSide::Remote {
                            cx.stop_propagation();
                            external_view.update(cx, |this, cx| {
                                this.enqueue_external_upload(
                                    paths,
                                    external_directory.clone(),
                                    window,
                                    cx,
                                );
                            });
                        }
                    })
                    .drag_over::<FileDrag>(|style, _, _, cx| style.bg(cx.theme().accent))
                    .on_drop(move |drag: &FileDrag, window, cx| {
                        cx.stop_propagation();
                        drop_view.update(cx, |this, cx| {
                            this.enqueue_batch(
                                drag.side,
                                drag.entries.borrow().clone(),
                                directory.clone(),
                                window,
                                cx,
                            );
                        });
                    })
                    // 功能：双列表模式不显示树；隐藏本地后在远程路径栏下提供目录树与列表；时间：2026-11-12；作者：lq。
                    .child(
                        if side == FileSide::Remote && !self.services.files.show_local {
                            h_resizable("remote-navigation-split")
                                .child(
                                    resizable_panel()
                                        .size(px(180.))
                                        .size_range(px(110.)..px(320.))
                                        .child(
                                            div()
                                                .size_full()
                                                .min_h_0()
                                                .overflow_hidden()
                                                .border_r_1()
                                                .border_color(cx.theme().border)
                                                .child(self.remote_directory_tree(cx)),
                                        ),
                                )
                                .child(
                                    resizable_panel()
                                        .size_range(px(140.)..Pixels::MAX)
                                        .child(files),
                                )
                                .into_any_element()
                        } else {
                            files
                        },
                    ),
            )
            .child(
                div()
                    .h(px(23.))
                    .px_2()
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(if error.is_some() {
                        cx.theme().danger
                    } else {
                        cx.theme().muted_foreground
                    })
                    .text_ellipsis()
                    .child(error.unwrap_or(selected)),
            )
            .into_any_element()
    }

    /// 功能：双侧文件管理器共享紧凑工具栏与底部传输状态；时间：2026-11-11；作者：lq。
    pub(super) fn files_page(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.services.sftp.is_none() && self.services.sftp_notice.is_none() {
            return div()
                .p_4()
                .text_sm()
                .child("SFTP 不可用；终端仍可继续使用。")
                .into_any_element();
        }
        let files = &self.services.files;
        let completed = self.services.transfer.completed.load(Ordering::Relaxed);
        let total = self.services.transfer.total.load(Ordering::Relaxed);
        let status = if let Some(notice) = &self.services.sftp_notice {
            format!("{notice} · 等待 {}", files.queue.len())
        } else if let Some(active) = &files.active {
            format!(
                "{} · {} / {} · 等待 {}",
                active.label(),
                format_bytes(completed),
                format_bytes(total),
                files.queue.len()
            )
        } else if self.status.as_ref() == "服务器已连接 · 终端与文件互不阻塞" {
            "拖到对侧文件夹或空白处传输 · 同名目标会提示冲突".into()
        } else {
            self.status.to_string()
        };
        v_flex()
            .size_full()
            .min_h_0()
            .child(
                h_flex()
                    .px_2()
                    .h(px(30.))
                    .flex_shrink_0()
                    .gap_3()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(div().text_xs().font_semibold().child("SFTP 文件"))
                    .child(div().flex_1())
                    // 功能：本地开关提供远程全宽模式，重新显示时保留路径与选择；时间：2026-11-12；作者：lq。
                    .child(
                        Button::new("toggle-local-files")
                            .ghost()
                            .xsmall()
                            .icon(UiIcon::Columns2)
                            .label(if files.show_local {
                                "隐藏本地"
                            } else {
                                "显示本地"
                            })
                            .tooltip("切换本地文件列表")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.services.files.show_local = !this.services.files.show_local;
                                this.sync_remote_tree(window, cx);
                                cx.notify();
                            })),
                    )
                    .child(
                        Checkbox::new("show-hidden")
                            .label("显示隐藏文件")
                            .checked(self.services.show_hidden)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.services.show_hidden = *checked;
                                this.refresh_file_selection(FileSide::Local);
                                this.refresh_file_selection(FileSide::Remote);
                                this.rebuild_remote_tree(false, cx);
                                cx.notify();
                            })),
                    ),
            )
            .child(div().flex_1().min_h_0().child(if files.show_local {
                h_resizable("server-file-split")
                    .child(
                        resizable_panel()
                            .size_range(px(180.)..Pixels::MAX)
                            .child(self.browser_panel(FileSide::Local, cx)),
                    )
                    .child(
                        resizable_panel()
                            .size_range(px(180.)..Pixels::MAX)
                            .child(self.browser_panel(FileSide::Remote, cx)),
                    )
                    .into_any_element()
            } else {
                // 功能：隐藏本地后远程占满文件区，内部切换为目录树与文件列表；时间：2026-11-12；作者：lq。
                self.browser_panel(FileSide::Remote, cx)
            }))
            .child(
                h_flex()
                    .id("transfer-status")
                    .test_support()
                    .h(px(29.))
                    .flex_shrink_0()
                    .px_2()
                    .gap_2()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .child(
                        Icon::new(if files.active.is_some() {
                            UiIcon::RefreshCw
                        } else {
                            UiIcon::Columns2
                        })
                        .xsmall(),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_ellipsis()
                            .text_color(if self.error {
                                cx.theme().danger
                            } else {
                                cx.theme().muted_foreground
                            })
                            .child(status),
                    )
                    // 功能：队列和最近结果收进菜单，避免挤压文件列表；时间：2026-11-11；作者：lq。
                    .child(
                        Button::new("transfer-history")
                            .ghost()
                            .xsmall()
                            .label("传输记录")
                            .dropdown_menu({
                                let queue: Vec<_> = files
                                    .queue
                                    .iter()
                                    .map(|item| {
                                        format!(
                                            "等待 · {} → {}",
                                            item.label(),
                                            item.target.display()
                                        )
                                    })
                                    .collect();
                                let history: Vec<_> = files.history.iter().cloned().collect();
                                let failures = files.failed.clone();
                                let view = cx.entity();
                                move |mut menu, _, _| {
                                    // 功能：显式关闭传输记录，沿用 Kit 菜单的鼠标和键盘关闭行为；时间：2026-12-07；作者：lq。
                                    menu = menu
                                        .item(
                                            PopupMenuItem::new("关闭传输记录")
                                                .icon(Icon::new(UiIcon::X)),
                                        )
                                        .separator();
                                    if queue.is_empty() && history.is_empty() {
                                        menu = menu.item(PopupMenuItem::label("暂无传输记录"));
                                    }
                                    for item in queue.iter().chain(history.iter()) {
                                        menu = menu.item(PopupMenuItem::label(item.clone()));
                                    }
                                    for request in &failures {
                                        let request = request.clone();
                                        let view = view.clone();
                                        menu = menu.item(
                                            PopupMenuItem::new(format!(
                                                "重试 · {} → {}",
                                                request.label(),
                                                request.target.display()
                                            ))
                                            .on_click(move |_, window, cx| {
                                                view.update(cx, |this, cx| {
                                                    this.enqueue_request(
                                                        request.clone(),
                                                        window,
                                                        cx,
                                                    );
                                                });
                                            }),
                                        );
                                    }
                                    menu
                                }
                            }),
                    )
                    .when(files.active.is_some(), |v| {
                        v.child(
                            Button::new("cancel-transfer")
                                .ghost()
                                .xsmall()
                                .label("取消当前")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.services.transfer.cancel.store(true, Ordering::Relaxed);
                                    cx.notify();
                                })),
                        )
                    })
                    .when(!files.queue.is_empty(), |v| {
                        v.child(
                            Button::new("clear-transfer-queue")
                                .ghost()
                                .xsmall()
                                .label("清空等待")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.services.files.queue.clear();
                                    cx.notify();
                                })),
                        )
                    }),
            )
            .into_any_element()
    }

    /// 功能：验收定位当前目录真实文件行后发送原生鼠标事件；时间：2026-11-11；作者：lq。
    #[cfg(feature = "ui-tests")]
    pub(crate) fn file_row(&self, remote: bool, path: &Path, cx: &App) -> (&'static str, usize) {
        let side = if remote {
            FileSide::Remote
        } else {
            FileSide::Local
        };
        let _ = cx;
        let browser = self.services.files.browser(side);
        let index = browser
            .visible_entries(self.services.show_hidden)
            .iter()
            .position(|entry| entry.path == path)
            .expect("file path must be in the current directory");
        browser.scroll.scroll_to_item(index, ScrollStrategy::Top);
        (
            if remote {
                "remote-entry"
            } else {
                "local-entry"
            },
            index,
        )
    }

    /// 功能：地址栏回车与刷新采用同一跳转逻辑；时间：2026-11-11；作者：lq。
    pub(super) fn subscribe_file_paths(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.subscribe_remote_tree(window, cx);
        for (side, input) in [
            (FileSide::Local, &self.services.local_directory),
            (FileSide::Remote, &self.services.remote_path),
        ] {
            self.services.files.subscriptions.push(cx.subscribe_in(
                input,
                window,
                move |this, _, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.refresh_browser(side, window, cx);
                    }
                },
            ));
        }
    }

    /// 功能：使用系统文件夹选择器跳转本地目录，取消时保留当前目录；时间：2026-11-11；作者：lq。
    fn choose_local_directory(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("选择本地文件夹".into()),
        });
        cx.spawn_in(window, async move |this, cx| match paths.await {
            Ok(Ok(Some(paths))) => {
                if let Some(path) = paths.first() {
                    let _ = this.update_in(cx, |this, window, cx| {
                        this.services.local_directory.update(cx, |input, cx| {
                            input.set_value(path.display().to_string(), window, cx)
                        });
                        this.refresh_local(window, cx);
                    });
                }
            }
            Ok(Ok(None)) => {}
            _ => {
                let _ = this.update(cx, |this, cx| {
                    this.status = "无法打开本地文件夹选择器，请在地址栏输入路径".into();
                    this.error = true;
                    cx.notify();
                });
            }
        })
        .detach();
    }
}

/// 功能：文件大小按二进制单位显示，避免长字节数挤占文件名；时间：2026-11-11；作者：lq。
fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.)
    } else {
        format!("{:.1} MiB", bytes as f64 / (1024. * 1024.))
    }
}
