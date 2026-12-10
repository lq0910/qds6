//! 功能：Alacritty 状态机与 SSH PTY，有限回滚、异步输入和断线状态；时间：2026-11-10；作者：lq。

use crate::ssh::{self, Reconnect, SshError, TunnelLease};
use alacritty_terminal::{
    Term,
    event::{Event, EventListener},
    grid::{Dimensions, Scroll},
    // 功能：复用终端原生选区以正确处理回滚、软换行和宽字符；时间：2026-11-16；作者：lq。
    index::{Boundary, Column, Direction, Line, Point, Side},
    selection::{Selection, SelectionType},
    term::{
        Config, TermMode,
        cell::Flags,
        search::{Match, RegexSearch},
    },
    vte::{
        Parser, Perform,
        ansi::{Color, NamedColor, Processor},
    },
};
use qds6_core::{TerminalPalette, TerminalTheme};
use std::{
    collections::VecDeque,
    io::{Read, Write},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};

/// 功能：终端协议响应回队列，拒绝远程 OSC52 剪贴板访问；时间：2026-11-10；作者：lq。
#[derive(Clone)]
pub struct Listener(Arc<Mutex<VecDeque<u8>>>);
impl EventListener for Listener {
    /// 功能：保留终端查询响应，不接受服务端访问系统剪贴板；时间：2026-11-10；作者：lq。
    fn send_event(&self, event: Event) {
        if let Event::PtyWrite(text) = event {
            let mut queue = self.0.lock().unwrap_or_else(|e| e.into_inner());
            if queue.len() + text.len() <= 65536 {
                queue.extend(text.bytes());
            }
        }
    }
}

/// 功能：可绘制单元，保存宽字符、组合字符与色彩语义；时间：2026-11-10；作者：lq。
#[derive(Clone)]
pub struct Cell {
    pub text: String,
    pub foreground: u32,
    pub background: u32,
    pub wide: bool,
    pub spacer: bool,
    pub bold: bool,
    pub underline: bool,
    pub cursor: bool,
    // 功能：将原生选区映射到绘制快照；时间：2026-11-16；作者：lq。
    pub selected: bool,
    // 功能：在网格坐标中高亮当前滚屏搜索结果；时间：2026-11-27；作者：lq。
    pub search_match: bool,
}

/// 功能：UI 快照在锁外绘制，网络 worker 不进入 GPUI；时间：2026-11-10；作者：lq。
pub struct Frame {
    pub rows: Vec<Vec<Cell>>,
    pub status: String,
    pub bracketed_paste: bool,
}

/// 功能：终端模型独立于会话以支持离线状态机验收；时间：2026-11-10；作者：lq。
pub struct Model {
    term: Term<Listener>,
    parser: Processor,
    responses: Arc<Mutex<VecDeque<u8>>>,
    pub status: String,
    // 功能：配色只影响快照映射，保留 VT 网格、历史和真彩色；时间：2026-11-11；作者：lq。
    theme: TerminalTheme,
    // 功能：按输出代次更新视图并跟踪搜索、远端目录；时间：2026-11-27；作者：lq。
    revision: u64,
    search: Option<(String, u64, Match)>,
    directory_parser: Parser,
    directory: ReportedDirectory,
}

/// 功能：读取 Shell 上报的 OSC 7 路径，仅作为当前 SSH 会话的文件导航目标；时间：2026-11-27；作者：lq。
#[derive(Default)]
struct ReportedDirectory(Option<String>);

impl Perform for ReportedDirectory {
    fn osc_dispatch(&mut self, fields: &[&[u8]], _: bool) {
        let [b"7", value] = fields else { return };
        self.0 = (|| {
            let value = value.strip_prefix(b"file://")?;
            let path = &value[value.iter().position(|&byte| byte == b'/')?..];
            let mut decoded = Vec::with_capacity(path.len());
            let mut remaining = path;
            while let Some((&byte, tail)) = remaining.split_first() {
                if byte == b'%' {
                    let hex = std::str::from_utf8(tail.get(..2)?).ok()?;
                    decoded.push(u8::from_str_radix(hex, 16).ok()?);
                    remaining = &tail[2..];
                } else {
                    decoded.push(byte);
                    remaining = tail;
                }
            }
            let path = String::from_utf8(decoded).ok()?;
            (!path.contains(char::is_control)).then_some(path)
        })();
    }
}

/// 功能：与 UI 无关的有效终端尺寸；时间：2026-11-10；作者：lq。
struct Size {
    columns: usize,
    rows: usize,
}
impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.rows
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.columns
    }
}

impl Model {
    /// 功能：限制终端维度和回滚行数，禁用 OSC52；时间：2026-11-10；作者：lq。
    pub fn new(columns: u16, rows: u16) -> Self {
        let responses = Arc::new(Mutex::new(VecDeque::new()));
        let config = Config {
            scrolling_history: 5000,
            osc52: alacritty_terminal::term::Osc52::Disabled,
            ..Default::default()
        };
        Self {
            term: Term::new(
                config,
                &Size {
                    columns: columns.clamp(20, 300) as usize,
                    rows: rows.clamp(5, 120) as usize,
                },
                Listener(responses.clone()),
            ),
            parser: Processor::new(),
            responses,
            status: "已连接".into(),
            theme: TerminalTheme::default(),
            revision: 0,
            search: None,
            directory_parser: Parser::new(),
            directory: ReportedDirectory::default(),
        }
    }

    /// 功能：按字节批次推进 VT 状态机；时间：2026-11-10；作者：lq。
    pub fn feed(&mut self, bytes: &[u8]) {
        self.parser.advance(&mut self.term, bytes);
        self.directory_parser.advance(&mut self.directory, bytes);
        self.revision = self.revision.wrapping_add(1);
    }

    /// 功能：检测后台输出、状态和尺寸变化，空闲时跳过网格重绘；时间：2026-11-27；作者：lq。
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// 功能：提供 Shell 最近上报的有效绝对目录；时间：2026-11-27；作者：lq。
    pub fn reported_directory(&self) -> Option<&str> {
        self.directory.0.as_deref()
    }

    /// 功能：按字面查找整个终端缓冲、循环定位并按真实网格坐标高亮；时间：2026-11-27；作者：lq。
    pub fn find_output(&mut self, query: &str, previous: bool) -> bool {
        self.search = self
            .search
            .take()
            .filter(|(text, revision, _)| text == query && *revision == self.revision);
        if query.is_empty() || query.chars().count() > 256 {
            return false;
        }
        let mut pattern = String::from("(?i)");
        for ch in query.chars() {
            if "\\.^$|?*+()[]{}".contains(ch) {
                pattern.push('\\');
            }
            pattern.push(ch);
        }
        let Ok(mut regex) = RegexSearch::new(&pattern) else {
            return false;
        };
        let (origin, direction, side) = if previous {
            let origin = self.search.as_ref().map_or_else(
                || self.selection_point(self.term.screen_lines() - 1, self.term.columns() - 1),
                |(_, _, range)| range.start().sub(&self.term, Boundary::None, 1),
            );
            (origin, Direction::Left, Side::Right)
        } else {
            let origin = self.search.as_ref().map_or_else(
                || self.selection_point(0, 0),
                |(_, _, range)| range.end().add(&self.term, Boundary::None, 1),
            );
            (origin, Direction::Right, Side::Left)
        };
        let Some(found) = self
            .term
            .search_next(&mut regex, origin, direction, side, None)
        else {
            return false;
        };
        self.term.scroll_to_point(*found.start());
        self.search = Some((query.to_owned(), self.revision, found));
        true
    }

    /// 功能：关闭或修改搜索时移除旧高亮；时间：2026-11-27；作者：lq。
    pub fn clear_search(&mut self) {
        self.search = None;
    }

    /// 功能：后台终端状态变化也能唤醒空闲视图；时间：2026-11-27；作者：lq。
    fn set_status(&mut self, status: &str) {
        self.status = status.into();
        self.revision = self.revision.wrapping_add(1);
    }

    /// 功能：退出旧 Shell 的应用模式，把可见输出推进历史，再从空白屏幕启动新 Shell；时间：2026-12-07；作者：lq。
    fn prepare_new_shell(&mut self) {
        self.parser = Processor::new();
        self.directory_parser = Parser::new();
        self.directory = ReportedDirectory::default();
        self.responses
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.feed(
            concat!(
                "\x1b[?1049l\x1b[?2004l\x1b[?1l\x1b[?6l\x1b[?7h\x1b[?25h",
                "\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1004l\x1b[4l\x1b[20l",
                "\x1b[0m\x1b>\x1b[2J\x1b[r[QDS6: SSH reconnected]\r\n",
            )
            .as_bytes(),
        );
        self.set_status("已自动重连 · 新 Shell");
    }

    /// 功能：切换主题重新映射现有网格，不清屏、不重连、不改服务端颜色；时间：2026-11-11；作者：lq。
    pub fn set_theme(&mut self, theme: TerminalTheme) {
        self.theme = theme;
    }

    /// 功能：限制 resize 尺寸并保留状态机内容；时间：2026-11-10；作者：lq。
    pub fn resize(&mut self, columns: u16, rows: u16) {
        self.term.resize(Size {
            columns: columns.clamp(20, 300) as usize,
            rows: rows.clamp(5, 120) as usize,
        });
        self.revision = self.revision.wrapping_add(1);
    }

    /// 功能：有界回滚滚动，输出不复制到无界文本缓冲；时间：2026-11-10；作者：lq。
    pub fn scroll(&mut self, lines: i32) {
        self.term.scroll_display(Scroll::Delta(lines));
    }

    /// 功能：按服务端 DEC 应用光标模式选择控制序列，支持 Vim/tmux；时间：2026-11-11；作者：lq。
    pub fn application_cursor(&self) -> bool {
        self.term.mode().contains(TermMode::APP_CURSOR)
    }

    /// 功能：把可视网格位置换算为含历史偏移的终端坐标；时间：2026-11-16；作者：lq。
    fn selection_point(&self, row: usize, column: usize) -> Point {
        Point::new(
            Line(
                row.min(self.term.screen_lines() - 1) as i32
                    - self.term.grid().display_offset() as i32,
            ),
            Column(column.min(self.term.columns() - 1)),
        )
    }

    /// 功能：单击开始拖选，双击选词，三击选行，沿用 Alacritty 字符边界；时间：2026-11-16；作者：lq。
    pub fn begin_selection(&mut self, row: usize, column: usize, right: bool, clicks: usize) {
        let kind = match clicks {
            2 => SelectionType::Semantic,
            3.. => SelectionType::Lines,
            _ => SelectionType::Simple,
        };
        self.term.selection = Some(Selection::new(
            kind,
            self.selection_point(row, column),
            if right { Side::Right } else { Side::Left },
        ));
    }

    /// 功能：拖动更新选区，支持反向和跨行选取；时间：2026-11-16；作者：lq。
    pub fn update_selection(&mut self, row: usize, column: usize, right: bool) {
        let point = self.selection_point(row, column);
        if let Some(selection) = &mut self.term.selection {
            selection.update(point, if right { Side::Right } else { Side::Left });
        }
    }

    /// 功能：输入命令后清除旧选区，避免继续复制旧输出；时间：2026-11-16；作者：lq。
    pub fn clear_selection(&mut self) {
        self.term.selection = None;
    }

    /// 功能：仅提取选中文字，保留硬换行并合并终端软换行；时间：2026-11-16；作者：lq。
    pub fn selected_text(&self) -> Option<String> {
        self.term
            .selection_to_string()
            .filter(|text| !text.is_empty())
    }

    /// 功能：从可视网格复制有界屏幕；时间：2026-11-10；作者：lq。
    pub fn text(&self) -> String {
        self.frame()
            .rows
            .iter()
            .map(|row| {
                row.iter()
                    .filter(|c| !c.spacer)
                    .map(|c| c.text.as_str())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// 功能：将 Alacritty 网格映射为 GPUI 颜色与游标单元；时间：2026-11-10；作者：lq。
    pub fn frame(&self) -> Frame {
        let palette = self.theme.palette();
        let content = self.term.renderable_content();
        let mut rows = vec![Vec::with_capacity(self.term.columns()); self.term.screen_lines()];
        for indexed in content.display_iter {
            let line = indexed.point.line.0 + content.display_offset as i32;
            if line < 0 || line as usize >= rows.len() {
                continue;
            }
            let source = indexed.cell;
            let mut text = source.c.to_string();
            if let Some(extra) = source.zerowidth() {
                text.extend(extra.iter());
            }
            let mut foreground = color(source.fg, true, &palette);
            let mut background = color(source.bg, false, &palette);
            if source.flags.contains(Flags::INVERSE) {
                std::mem::swap(&mut foreground, &mut background);
            }
            if source.flags.contains(Flags::HIDDEN) {
                foreground = background;
            }
            rows[line as usize].push(Cell {
                text,
                foreground,
                background,
                wide: source.flags.contains(Flags::WIDE_CHAR),
                spacer: source
                    .flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER),
                bold: source.flags.contains(Flags::BOLD),
                underline: source.flags.contains(Flags::UNDERLINE),
                cursor: content.cursor.point == indexed.point
                    && self.term.mode().contains(TermMode::SHOW_CURSOR),
                // 功能：宽字符任意半格被选中时整字高亮；时间：2026-11-16；作者：lq。
                selected: content.selection.is_some_and(|selection| {
                    selection.contains(indexed.point)
                        || (source.flags.contains(Flags::WIDE_CHAR)
                            && selection
                                .contains(Point::new(indexed.point.line, indexed.point.column + 1)))
                }),
                search_match: self.search.as_ref().is_some_and(|(_, revision, range)| {
                    *revision == self.revision && range.contains(&indexed.point)
                }),
            });
        }
        Frame {
            rows,
            status: self.status.clone(),
            bracketed_paste: self.term.mode().contains(TermMode::BRACKETED_PASTE),
        }
    }
}

/// 功能：主题接管默认色及 ANSI16，扩展256与显式真彩色保持原值；时间：2026-11-11；作者：lq。
fn color(value: Color, foreground: bool, palette: &TerminalPalette) -> u32 {
    match value {
        Color::Spec(c) => (u32::from(c.r) << 16) | (u32::from(c.g) << 8) | u32::from(c.b),
        Color::Named(NamedColor::Background) => palette.background,
        Color::Named(NamedColor::Foreground | NamedColor::BrightForeground) => palette.foreground,
        Color::Named(NamedColor::Cursor) => palette.cursor,
        Color::Named(c) if (c as usize) < 16 => palette.ansi[c as usize],
        Color::Indexed(i) if i < 16 => palette.ansi[i as usize],
        Color::Indexed(i) if i >= 232 => {
            let n = 8 + u32::from(i - 232) * 10;
            (n << 16) | (n << 8) | n
        }
        Color::Indexed(i) => {
            let i = u32::from(i - 16);
            let component = |n| if n == 0 { 0 } else { 55 + n * 40 };
            (component(i / 36) << 16) | (component(i / 6 % 6) << 8) | component(i % 6)
        }
        _ => {
            if foreground {
                palette.foreground
            } else {
                palette.background
            }
        }
    }
}

/// 功能：终端句柄保留模型和尺寸，重连期间关闭输入；时间：2026-12-07；作者：lq。
pub struct TerminalSession {
    pub model: Arc<Mutex<Model>>,
    commands: SyncSender<Vec<u8>>,
    accepting_input: Arc<Mutex<bool>>,
    dimensions: Arc<Mutex<(u16, u16)>>,
    stop: Arc<AtomicBool>,
}

impl TerminalSession {
    /// 功能：原生配色验收的离线终端，不连接服务，不进入发行构建；时间：2026-11-11；作者：lq。
    #[cfg(feature = "test-support")]
    pub fn theme_fixture(text: &str) -> Self {
        let mut model = Model::new(100, 24);
        model.feed(text.as_bytes());
        model.status = "离线配色演示 · 无网络连接".into();
        let (commands, _) = mpsc::sync_channel(1);
        Self {
            model: Arc::new(Mutex::new(model)),
            commands,
            accepting_input: Arc::new(Mutex::new(false)),
            dimensions: Arc::new(Mutex::new((100, 24))),
            stop: Arc::new(AtomicBool::new(false)),
        }
    }

    /// 功能：离线验收读取 SSH 终端输入队列收到的字节；时间：2026-12-10；作者：lq。
    #[cfg(feature = "test-support")]
    pub fn input_fixture(text: &str) -> (Self, Receiver<Vec<u8>>) {
        let mut session = Self::theme_fixture(text);
        let (commands, receiver) = mpsc::sync_channel(128);
        session.commands = commands;
        session.accepting_input = Arc::new(Mutex::new(true));
        (session, receiver)
    }

    /// 功能：保留独立终端调用入口，实际连接在后台创建；时间：2026-12-07；作者：lq。
    pub fn start(session: ssh2::Session, columns: u16, rows: u16) -> Result<Self, String> {
        Self::start_with_reconnect(session, None, (columns, rows), None)
    }

    /// 功能：请求交互 Shell，后台检测断线并重新认证，沿用当前标签和终端模型；时间：2026-12-07；作者：lq。
    pub fn start_with_reconnect(
        session: ssh2::Session,
        tunnel: Option<Arc<TunnelLease>>,
        size: (u16, u16),
        reconnect: Option<Reconnect>,
    ) -> Result<Self, String> {
        let channel = open_pty(&session, size).map_err(|error| error.to_string())?;
        let model = Arc::new(Mutex::new(Model::new(size.0, size.1)));
        let stop = Arc::new(AtomicBool::new(false));
        let dimensions = Arc::new(Mutex::new(size));
        let accepting_input = Arc::new(Mutex::new(true));
        let (commands, receiver) = mpsc::sync_channel(128);
        let worker = PtyWorker {
            model: model.clone(),
            stop: stop.clone(),
            dimensions: dimensions.clone(),
            accepting_input: accepting_input.clone(),
            receiver,
        };
        thread::spawn(move || worker.run((session, tunnel, channel, size), reconnect));
        Ok(Self {
            model,
            commands,
            accepting_input,
            dimensions,
            stop,
        })
    }

    /// 功能：限制输入大小和队列，连接失效后丢弃旧输入；时间：2026-12-07；作者：lq。
    pub fn input(&self, bytes: Vec<u8>) -> Result<(), String> {
        if bytes.len() > 65536 {
            return Err("单次终端输入超过 64 KiB".into());
        }
        let accepting = self
            .accepting_input
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !*accepting {
            return Err("终端当前不可输入".into());
        }
        self.commands
            .try_send(bytes)
            .map_err(|_| "终端输入队列繁忙".into())
    }

    /// 功能：让界面在重连期间优先展示 SSH 生命周期状态；时间：2026-12-07；作者：lq。
    pub fn accepts_input(&self) -> bool {
        *self
            .accepting_input
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// 功能：粘贴尊重服务端 bracketed paste 模式并过滤注入结束标记；时间：2026-11-10；作者：lq。
    pub fn paste(&self, text: &str) -> Result<(), String> {
        let bracketed = self
            .model
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .term
            .mode()
            .contains(TermMode::BRACKETED_PASTE);
        let text = text.replace('\u{1b}', "").replace("\r\n", "\n");
        self.input(if bracketed {
            format!("\x1b[200~{text}\x1b[201~").into_bytes()
        } else {
            text.replace('\n', "\r").into_bytes()
        })
    }

    /// 功能：记录最新尺寸，重连时也能同步到新 PTY；时间：2026-12-07；作者：lq。
    pub fn resize(&self, columns: u16, rows: u16) {
        *self.dimensions.lock().unwrap_or_else(|e| e.into_inner()) =
            (columns.clamp(20, 300), rows.clamp(5, 120));
        self.model
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .resize(columns, rows);
    }
}

/// 功能：交互通道创建失败时保留网络错误分类，允许暂时性错误继续重连；时间：2026-12-07；作者：lq。
fn open_pty(
    session: &ssh2::Session,
    (columns, rows): (u16, u16),
) -> Result<ssh2::Channel, SshError> {
    let mut channel = session
        .channel_session()
        .map_err(|e| ssh::connection_error(e, "无法创建 SSH 通道"))?;
    let _ = channel.setenv("LANG", "C.UTF-8");
    channel
        .request_pty(
            "xterm-256color",
            None,
            Some((u32::from(columns), u32::from(rows), 0, 0)),
        )
        .map_err(|e| ssh::connection_error(e, "无法建立远端 PTY"))?;
    channel
        .handle_extended_data(ssh2::ExtendedData::Merge)
        .map_err(|e| ssh::connection_error(e, "无法合并终端输出"))?;
    channel
        .shell()
        .map_err(|e| ssh::connection_error(e, "无法启动交互 Shell"))?;
    session.set_blocking(false);
    Ok(channel)
}

/// 功能：后台独占 PTY 与输入队列，每次重连使用新的 SSH 传输；时间：2026-12-07；作者：lq。
struct PtyWorker {
    model: Arc<Mutex<Model>>,
    stop: Arc<AtomicBool>,
    dimensions: Arc<Mutex<(u16, u16)>>,
    accepting_input: Arc<Mutex<bool>>,
    receiver: Receiver<Vec<u8>>,
}

/// 功能：一条 PTY 生命周期内持有 SSH 会话和跳板；时间：2026-12-07；作者：lq。
type Pty = (
    ssh2::Session,
    Option<Arc<TunnelLease>>,
    ssh2::Channel,
    (u16, u16),
);

impl PtyWorker {
    /// 功能：仅网络故障触发自动重连，Shell 主动退出时结束会话；时间：2026-12-07；作者：lq。
    fn run(self, mut pty: Pty, reconnect: Option<Reconnect>) {
        loop {
            let (session, tunnel, mut channel, size) = pty;
            let disconnected = self.pump(&session, &mut channel, size);
            *self
                .accepting_input
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = false;
            while self.receiver.try_recv().is_ok() {}
            drop((channel, session, tunnel));
            if self.stop.load(Ordering::Relaxed) {
                return;
            }
            if !disconnected {
                self.status("会话已结束");
                return;
            }
            let Some(connect) = &reconnect else {
                self.status("连接已断开");
                return;
            };
            let mut attempt = 0;
            pty = loop {
                let delay = ssh::retry_delay(attempt);
                self.status(&format!("连接已断开 · {} 秒后自动重连", delay.as_secs()));
                // 功能：关闭标签会销毁发送端并唤醒退避，无需等到下一次重连；时间：2026-12-07；作者：lq。
                if !matches!(
                    self.receiver.recv_timeout(delay),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) || self.stop.load(Ordering::Relaxed)
                {
                    return;
                }
                self.status("正在自动重连…");
                let size = *self.dimensions.lock().unwrap_or_else(|e| e.into_inner());
                match connect().and_then(|(session, tunnel)| {
                    let channel = open_pty(&session, size)?;
                    Ok((session, tunnel, channel, size))
                }) {
                    Ok(pty) => break pty,
                    Err(SshError::Network(_)) => attempt = attempt.saturating_add(1),
                    Err(error) => {
                        self.status(&format!("自动重连已停止 · {error}"));
                        return;
                    }
                }
            };
            if self.stop.load(Ordering::Relaxed) {
                return;
            }
            self.model
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .prepare_new_shell();
            *self
                .accepting_input
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = true;
        }
    }

    /// 功能：非阻塞处理 PTY，空闲时用需要服务端确认的 SSH 通道探测失效连接；时间：2026-12-07；作者：lq。
    fn pump(
        &self,
        session: &ssh2::Session,
        channel: &mut ssh2::Channel,
        mut size: (u16, u16),
    ) -> bool {
        let mut buffer = [0; 32768];
        let mut pending = VecDeque::new();
        let mut last_response = Instant::now();
        let mut rejected_size = None;
        while !self.stop.load(Ordering::Relaxed) {
            if pending.len() < 1024 * 1024 {
                for _ in 0..16 {
                    let Ok(bytes) = self.receiver.try_recv() else {
                        break;
                    };
                    pending.extend(bytes);
                }
            }
            let desired = *self.dimensions.lock().unwrap_or_else(|e| e.into_inner());
            if desired != size && rejected_size != Some(desired) {
                match channel.request_pty_size(
                    u32::from(desired.0),
                    u32::from(desired.1),
                    None,
                    None,
                ) {
                    Ok(()) => {
                        size = desired;
                        rejected_size = None;
                    }
                    Err(error) if error.code() == ssh2::ErrorCode::Session(-37) => {}
                    Err(error) if ssh::connection_lost(&error) => return true,
                    Err(_) => rejected_size = Some(desired),
                }
            }
            if !pending.is_empty() {
                match channel.write(pending.make_contiguous()) {
                    Ok(n) => {
                        pending.drain(..n);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(_) => return !channel.eof(),
                }
            }
            match channel.read(&mut buffer) {
                Ok(0) if channel.eof() => return false,
                Ok(n) if n > 0 => {
                    last_response = Instant::now();
                    let mut model = self.model.lock().unwrap_or_else(|e| e.into_inner());
                    model.feed(&buffer[..n]);
                    pending.extend(
                        model
                            .responses
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .drain(..),
                    );
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => return true,
            }
            if last_response.elapsed() >= Duration::from_secs(20) {
                session.set_timeout(4_000);
                session.set_blocking(true);
                let response = session.channel_session();
                let disconnected = response.as_ref().is_err_and(ssh::connection_lost);
                drop(response);
                session.set_blocking(false);
                if disconnected {
                    return true;
                }
                last_response = Instant::now();
            }
            thread::sleep(Duration::from_millis(8));
        }
        false
    }

    /// 功能：通过模型代次通知终端连接状态变化；时间：2026-12-07；作者：lq。
    fn status(&self, status: &str) {
        self.model
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_status(status);
    }
}

impl Drop for TerminalSession {
    /// 功能：会话关闭不等待网络阻塞或重放命令；时间：2026-11-10；作者：lq。
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 功能：重连保留旧输出，同时清除旧 Shell 目录与粘贴模式；时间：2026-12-07；作者：lq。
    #[test]
    fn new_shell_preserves_scrollback_and_resets_session_modes() {
        let mut model = Model::new(50, 6);
        model.feed(b"old shell output\r\n\x1b]7;file://server/srv/old\x07\x1b[?2004h\x1b[?1049h");
        model.prepare_new_shell();
        model.feed(b"new shell output\r\n");
        assert!(!model.frame().bracketed_paste);
        assert_eq!(model.reported_directory(), None);
        assert!(model.find_output("old shell output", true));
        assert!(model.find_output("new shell output", false));
    }

    /// 功能：验证超出屏幕的字面结果可循环定位，中文及正则字符保持原义；时间：2026-11-27；作者：lq。
    #[test]
    fn terminal_search_finds_and_navigates_scrollback() {
        let mut model = Model::new(40, 5);
        model.feed(
            "ERROR[1] 中文\r\nline1\r\nline2\r\nline3\r\nline4\r\nline5\r\nerror[1] current"
                .as_bytes(),
        );
        assert!(model.find_output("error[1]", false));
        let recent = *model.search.as_ref().unwrap().2.start();
        assert!(recent.line.0 >= 0);
        assert!(model.find_output("error[1]", false));
        let older = *model.search.as_ref().unwrap().2.start();
        assert!(older.line.0 < 0);
        assert!(
            model
                .frame()
                .rows
                .iter()
                .flatten()
                .any(|cell| cell.search_match)
        );
        assert!(model.find_output("error[1]", true));
        assert_eq!(*model.search.as_ref().unwrap().2.start(), recent);
        assert!(model.find_output("中文", true));
        assert!(!model.find_output("unmatched", false));
    }

    /// 功能：覆盖跨读取分片的 OSC 7、安全的路径解码和非法控制符拒绝；时间：2026-11-27；作者：lq。
    #[test]
    fn reports_only_valid_osc_directories() {
        let mut model = Model::new(40, 5);
        model.feed(b"\x1b]7;file://server/srv/app%20");
        assert!(model.reported_directory().is_none());
        model.feed(b"%E4%B8%AD\x1b\\");
        assert_eq!(model.reported_directory(), Some("/srv/app 中"));
        model.feed(b"\x1b]7;file://server/srv/invalid%0Apath\x07");
        assert!(model.reported_directory().is_none());
    }
    /// 功能：验证局部、反向、多行选区及单击清空，避免复制整屏回归；时间：2026-11-16；作者：lq。
    #[test]
    fn output_selection_copies_only_selected_cells_in_both_directions() {
        let mut model = Model::new(80, 24);
        model.feed(b"alpha beta gamma\r\nnext line");
        model.begin_selection(0, 6, false, 1);
        assert_eq!(model.selected_text(), None);
        model.update_selection(0, 9, true);
        assert_eq!(model.selected_text().as_deref(), Some("beta"));
        let frame = model.frame();
        assert!(!frame.rows[0][5].selected);
        assert!(frame.rows[0][6..10].iter().all(|cell| cell.selected));
        assert!(!frame.rows[0][10].selected);
        model.begin_selection(0, 9, true, 1);
        model.update_selection(0, 6, false);
        assert_eq!(model.selected_text().as_deref(), Some("beta"));
        model.update_selection(1, 3, true);
        assert_eq!(model.selected_text().as_deref(), Some(" gamma\nnext"));
        model.clear_selection();
        assert_eq!(model.selected_text(), None);
        assert!(
            model
                .frame()
                .rows
                .iter()
                .flatten()
                .all(|cell| !cell.selected)
        );
    }

    /// 功能：宽字符半格及组合字符复制完整，软换行合并、硬换行保留；时间：2026-11-16；作者：lq。
    #[test]
    fn output_selection_preserves_unicode_and_terminal_line_breaks() {
        let mut model = Model::new(20, 5);
        model.feed("A中文e\u{301}Z".as_bytes());
        model.begin_selection(0, 2, false, 1);
        model.update_selection(0, 5, true);
        assert_eq!(model.selected_text().as_deref(), Some("中文e\u{301}"));
        assert!(model.frame().rows[0][1].selected);

        let mut model = Model::new(20, 5);
        model.feed(b"01234567890123456789wrapped\r\nnext");
        model.begin_selection(0, 15, false, 1);
        model.update_selection(1, 6, true);
        assert_eq!(model.selected_text().as_deref(), Some("56789wrapped"));
        model.update_selection(2, 3, true);
        assert_eq!(model.selected_text().as_deref(), Some("56789wrapped\nnext"));
    }

    /// 功能：回滚中的选区随历史定位，双击选词和三击选行保持终端语义；时间：2026-11-16；作者：lq。
    #[test]
    fn output_selection_handles_scrollback_words_and_lines() {
        let mut model = Model::new(20, 5);
        model.feed(b"alpha beta\r\nline1\r\nline2\r\nline3\r\nline4\r\nline5");
        model.scroll(1);
        model.begin_selection(0, 7, false, 2);
        assert_eq!(model.selected_text().as_deref(), Some("beta"));
        assert!(
            model.frame().rows[0][6..10]
                .iter()
                .all(|cell| cell.selected)
        );
        model.scroll(-1);
        assert_eq!(model.selected_text().as_deref(), Some("beta"));
        assert!(
            model
                .frame()
                .rows
                .iter()
                .flatten()
                .all(|cell| !cell.selected)
        );
        model.begin_selection(0, 2, false, 3);
        assert_eq!(model.selected_text().as_deref(), Some("line1\n"));
    }

    /// 功能：验证光标定位、备用屏幕、宽字符与回滚上限；时间：2026-11-10；作者：lq。
    #[test]
    fn vt_state_machine_handles_fullscreen_and_wide_text() {
        let mut model = Model::new(80, 24);
        model.feed("hello\r\n中文\x1b[31m红\x1b[0m".as_bytes());
        assert!(model.text().contains("中文红"));
        model.feed(b"\x1b[?1h");
        assert!(model.application_cursor());
        model.feed(b"\x1b[?1l");
        assert!(!model.application_cursor());
        model.feed(b"\x1b[?1049h\x1b[2J\x1b[HVIM\x1b[10;5Hstatus");
        assert!(model.text().starts_with("VIM"));
        model.feed(b"\x1b[?1049l");
        assert!(model.text().contains("hello"));
        for _ in 0..6000 {
            model.feed(b"line\r\n");
        }
        assert!(model.term.grid().history_size() <= 5000);
        model.resize(100, 30);
        assert_eq!(model.frame().rows.len(), 30);
    }

    /// 功能：四套主题重映射现有 ANSI 网格，保留真彩色、反显、隐藏文字和输出；时间：2026-11-11；作者：lq。
    #[test]
    fn terminal_theme_recolors_existing_output_without_losing_semantics() {
        let mut model = Model::new(80, 24);
        model.feed(b"A\x1b[31mR\x1b[38;2;17;34;51mT\x1b[0;7mI\x1b[0;8mH\x1b[0m");
        let text = model.text();
        for theme in TerminalTheme::ALL {
            model.set_theme(theme);
            let palette = theme.palette();
            let frame = model.frame();
            assert_eq!(frame.rows[0][0].foreground, palette.foreground);
            assert_eq!(frame.rows[0][0].background, palette.background);
            assert_eq!(frame.rows[0][1].foreground, palette.ansi[1]);
            assert_eq!(frame.rows[0][2].foreground, 0x112233);
            assert_eq!(frame.rows[0][3].foreground, palette.background);
            assert_eq!(frame.rows[0][3].background, palette.foreground);
            assert_eq!(frame.rows[0][4].foreground, frame.rows[0][4].background);
            assert_eq!(model.text(), text);
        }
    }
}
