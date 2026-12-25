//! myssh-rs —— Rust + GPU 自绘的 SSH 终端。
//!
//! 架构：
//!   winit 窗口 + pixels(wgpu) 渲染
//!   alacritty_terminal 提供终端语义
//!   russh 提供 SSH
//!
//! 单进程、无 WebView、无 JS 运行时 —— 内存基线就是 Go 版的三分之一。

mod font;
mod renderer;
mod sessions;
mod ssh;
mod term;

use anyhow::{Context, Result};
use alacritty_terminal::vte::ansi::Rgb;
use renderer::Renderer;
use std::sync::Arc;
use winit::application::ApplicationHandler;
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::{Window, WindowId};

/// 用户事件：目前不需要携带数据，保留类型参数供后续扩展。
enum UserEvent {}

/// 界面模式。阶段 1b 引入 Welcome（会话列表/快速连接输入）。
#[derive(PartialEq, Clone, Copy)]
enum Mode {
    /// 会话列表；input 非空时是「新建/快速连接」的输入行
    Welcome,
    /// 已连上，按键直接发给远端
    Terminal,
}

struct App {
    /// CLI 直接给的连接参数；None 表示无参数启动，进 Welcome
    params: Option<ssh::ConnectParams>,
    mode: Mode,
    /// Welcome 页的会话文件（保存时整体写回，folders 原样保留）
    saved: sessions::SessionsFile,
    /// 列表选中项
    sel: usize,
    /// 新建/快速连接输入框内容
    input: String,
    /// 输入模式已激活（还没打字符时 input 为空，但仍要显示输入行）
    input_pending: bool,
    /// 输入框用途：true = 保存到列表（N），false = 只连不存（Q）
    input_save: bool,
    /// 最近一次连接失败的原因，画在 Welcome 页顶部
    notice: Option<String>,
    window: Option<Arc<Window>>,
    renderer: Option<Renderer>,
    terminal: term::Terminal,
    cmd_tx: Option<tokio::sync::mpsc::UnboundedSender<ssh::Cmd>>,
    evt_rx: Option<tokio::sync::mpsc::UnboundedReceiver<ssh::Event>>,
    runtime: tokio::runtime::Runtime,
    modifiers: ModifiersState,
    /// 有脏标记才重绘，空闲时不烧 CPU
    dirty: bool,
    /// 鼠标拖选：按下左键时记起点（屏幕 cell 坐标），拖动中更新终点。
    mouse_anchor: Option<(usize, usize)>,
    mouse_down: bool,
    /// 最近一次鼠标位置（物理像素），MouseInput 时没有位置，用它换算 cell。
    last_cursor_pos: (f64, f64),
    /// 剪贴板（初始化失败则 None，如无显示服务器）。
    clipboard: Option<arboard::Clipboard>,
}

impl App {
    fn new(params: Option<ssh::ConnectParams>) -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        Ok(Self {
            params,
            mode: Mode::Welcome,
            saved: sessions::load(),
            sel: 0,
            input: String::new(),
            input_pending: false,
            input_save: false,
            notice: None,
            window: None,
            renderer: None,
            terminal: term::Terminal::new(80, 24),
            cmd_tx: None,
            evt_rx: None,
            runtime,
            modifiers: ModifiersState::empty(),
            dirty: true,
            mouse_anchor: None,
            mouse_down: false,
            last_cursor_pos: (0.0, 0.0),
            clipboard: arboard::Clipboard::new().ok(),
        })
    }

    /// 按窗口尺寸算行列数并通知 SSH。
    fn sync_size(&mut self) {
        let (Some(r), Some(tx)) = (self.renderer.as_ref(), self.cmd_tx.as_ref()) else {
            return;
        };
        let (w, h) = r.size();
        let (cw, ch) = r.cell_size();
        let cols = (w / cw.max(1)).max(1) as usize;
        let rows = (h / ch.max(1)).max(1) as usize;
        if cols != self.terminal.cols() || rows != self.terminal.rows() {
            self.terminal.resize(cols, rows);
            let _ = tx.send(ssh::Cmd::Resize {
                cols: cols as u32,
                rows: rows as u32,
            });
            self.dirty = true;
        }
    }

    fn handle_ssh_events(&mut self) {
        let Some(rx) = self.evt_rx.as_mut() else { return };
        while let Ok(evt) = rx.try_recv() {
            match evt {
                ssh::Event::Data(bytes) => {
                    self.terminal.feed(&bytes);
                    self.dirty = true;
                }
                ssh::Event::Closed { reason } => {
                    self.terminal.feed(
                        format!("\r\n\x1b[33m[连接已关闭：{reason}]\x1b[0m\r\n").as_bytes(),
                    );
                    self.dirty = true;
                }
            }
        }
    }

    fn send_key(&mut self, bytes: Vec<u8>) {
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(ssh::Cmd::Data(bytes));
        }
    }

    /// 处理剪贴板快捷键。返回 true 表示已处理（不再发给终端）。
    fn handle_clipboard_shortcut(&mut self, event: &winit::event::KeyEvent) -> bool {
        let ctrl = self.modifiers.control_key();
        let shift = self.modifiers.shift_key();
        if !ctrl {
            return false;
        }
        let is_c = matches!(&event.logical_key, Key::Character(c) if c.eq_ignore_ascii_case("c"));
        let is_v = matches!(&event.logical_key, Key::Character(v) if v.eq_ignore_ascii_case("v"));
        match (is_c, is_v) {
            (true, _) if !shift => {
                // Ctrl+C：有选区 → 复制；无选区 → 返回 false 让 key_to_bytes 发 ^C
                if self.terminal.selection().is_some() {
                    self.copy_selection();
                    true
                } else {
                    false
                }
            }
            (true, _) => {
                // Ctrl+Shift+C：强制复制（有选区）
                if self.terminal.selection().is_some() {
                    self.copy_selection();
                }
                true
            }
            (_, true) => {
                // Ctrl+V / Ctrl+Shift+V：粘贴文字（文件上传留阶段 3）
                self.paste_text();
                true
            }
            _ => false,
        }
    }

    fn copy_selection(&mut self) {
        if let Some(text) = self.terminal.selection_text() {
            if let Some(clip) = self.clipboard.as_mut() {
                if let Err(e) = clip.set_text(text) {
                    log::warn!("写剪贴板失败: {e}");
                }
            }
            self.terminal.clear_selection();
            self.dirty = true;
        }
    }

    fn paste_text(&mut self) {
        let text = match self.clipboard.as_mut().map(|c| c.get_text()) {
            Some(Ok(t)) => t,
            _ => return,
        };
        if text.is_empty() {
            return;
        }
        // 多行粘贴不弹确认框（阶段 1 简化，myssh-wails 有多行确认，留阶段 3）。
        // 开了 bracketed paste 的 shell 会把它当一段文本，不会逐行执行。
        let bytes = self.terminal.paste_bytes(&text);
        self.send_key(bytes);
    }

    /// 建连。成功切到 Terminal 模式；失败留在 Welcome 并把原因写进 notice。
    fn connect(&mut self, params: ssh::ConnectParams) {
        let label = format!("{}@{}:{}", params.user, params.host, params.port);
        log::info!("连接 {label}");
        let handle = self.runtime.handle().clone();
        match self
            .runtime
            .block_on(async { ssh::spawn(params, &handle).await })
        {
            Ok((tx, rx)) => {
                self.cmd_tx = Some(tx);
                self.evt_rx = Some(rx);
                self.mode = Mode::Terminal;
                self.notice = None;
                self.terminal = term::Terminal::new(self.terminal.cols(), self.terminal.rows());
                self.sync_size();
            }
            Err(e) => {
                log::warn!("连接 {label} 失败: {e:#}");
                self.notice = Some(format!("连接 {label} 失败：{e:#}"));
            }
        }
        self.dirty = true;
    }

    /// 回到会话列表。终端内容丢掉（阶段 1b 不做多会话保活）。
    fn back_to_welcome(&mut self) {
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(ssh::Cmd::Close);
        }
        self.cmd_tx = None;
        self.evt_rx = None;
        self.mode = Mode::Welcome;
        self.saved = sessions::load();
        self.sel = self.sel.min(self.saved.sessions.len().saturating_sub(1));
        self.dirty = true;
    }

    /// Welcome 页的按键。返回 true 表示已消费。
    fn welcome_key(&mut self, event: &winit::event::KeyEvent, event_loop: &ActiveEventLoop) -> bool {
        let n = self.saved.sessions.len();

        // 输入中：只认回车 / 退格 / Esc，其余字符进输入框
        if !self.input.is_empty() || self.input_pending {
            match &event.logical_key {
                Key::Named(NamedKey::Enter) => {
                    let text = std::mem::take(&mut self.input);
                    self.input_pending = false;
                    self.finish_input(&text);
                    return true;
                }
                Key::Named(NamedKey::Escape) => {
                    self.input.clear();
                    self.input_pending = false;
                    self.dirty = true;
                    return true;
                }
                Key::Named(NamedKey::Backspace) => {
                    self.input.pop();
                    if self.input.is_empty() {
                        self.input_pending = false;
                    }
                    self.dirty = true;
                    return true;
                }
                Key::Character(s) if !self.modifiers.control_key() => {
                    self.input.push_str(s);
                    self.dirty = true;
                    return true;
                }
                _ => return true,
            }
        }

        match &event.logical_key {
            Key::Named(NamedKey::ArrowUp) => {
                if n > 0 {
                    self.sel = if self.sel == 0 { n - 1 } else { self.sel - 1 };
                    self.dirty = true;
                }
            }
            Key::Named(NamedKey::ArrowDown) => {
                if n > 0 {
                    self.sel = (self.sel + 1) % n;
                    self.dirty = true;
                }
            }
            Key::Named(NamedKey::Enter) => {
                if let Some(s) = self.saved.sessions.get(self.sel).cloned() {
                    let p = s.connect_params(self.params_known_hosts());
                    self.connect(p);
                }
            }
            Key::Character(c) if c.eq_ignore_ascii_case("n") && !self.modifiers.control_key() => {
                self.input_pending = true;
                self.input_save = true;
                self.dirty = true;
            }
            Key::Character(c) if c.eq_ignore_ascii_case("q") && !self.modifiers.control_key() => {
                self.input_pending = true;
                self.input_save = false;
                self.dirty = true;
            }
            Key::Named(NamedKey::Escape) => event_loop.exit(),
            _ => return false,
        }
        true
    }

    /// 输入框回车：解析 `user@host[:port]`，连接；N 进来的顺带存进列表。
    fn finish_input(&mut self, text: &str) {
        let Some((user, host, port)) = sessions::parse_target(text) else {
            self.notice = Some(format!("无法解析「{text}」，格式应为 user@host[:port]"));
            self.dirty = true;
            return;
        };
        let session = sessions::SavedSession {
            id: sessions::new_id(&host),
            name: format!("{user}@{host}"),
            host: host.clone(),
            port,
            username: user,
            auth: sessions::Auth {
                method: "password".into(),
                ..Default::default()
            },
        };
        if self.input_save {
            self.saved.sessions.push(session.clone());
            if let Err(e) = sessions::save(&self.saved) {
                self.notice = Some(format!("保存会话失败：{e:#}"));
            } else {
                self.sel = self.saved.sessions.len() - 1;
            }
        }
        let p = session.connect_params(self.params_known_hosts());
        self.connect(p);
    }

    fn params_known_hosts(&self) -> Option<std::path::PathBuf> {
        default_known_hosts()
    }

    /// Welcome 页画成字符网格。返回 (cells, 光标)。
    fn welcome_cells(&self) -> (Vec<term::DrawCell>, Option<(usize, usize, bool)>) {
        let cols = self.terminal.cols().max(1);
        let rows = self.terminal.rows().max(1);
        welcome_cells(
            &self.saved.sessions,
            self.sel,
            self.notice.as_deref(),
            if self.input_pending || !self.input.is_empty() {
                Some((self.input.as_str(), self.input_save))
            } else {
                None
            },
            cols,
            rows,
        )
    }
}

/// Welcome 页的绘制逻辑（纯函数，便于单测）。
fn welcome_cells(
    sessions: &[sessions::SavedSession],
    sel: usize,
    notice: Option<&str>,
    input: Option<(&str, bool)>,
    cols: usize,
    rows: usize,
) -> (Vec<term::DrawCell>, Option<(usize, usize, bool)>) {
    let mut cells = Vec::with_capacity(cols * rows);
    let dim = Rgb { r: 0x88, g: 0x88, b: 0x88 };
    let accent = Rgb { r: 0x6c, g: 0xa8, b: 0xff };
    let err = Rgb { r: 0xff, g: 0x6c, b: 0x6c };
    let hl_bg = Rgb { r: 0x30, g: 0x50, b: 0x80 };

    let mut lines: Vec<(String, Rgb)> = Vec::new();
    lines.push((" myssh-rs  —  SSH 终端".into(), accent));
    lines.push((String::new(), dim));
    if let Some(n) = notice {
        lines.push((format!(" {n}"), err));
        lines.push((String::new(), dim));
    }
    // 列表起始行号（高亮判定用）
    let list_start = lines.len();
    if sessions.is_empty() {
        lines.push((" 还没有保存的会话。".into(), dim));
    } else {
        for (i, s) in sessions.iter().enumerate() {
            let mark = if i == sel { ">" } else { " " };
            lines.push((
                format!(" {mark} {:<24} {}@{}:{}", s.name, s.username, s.host, s.port),
                term::DEFAULT_FG,
            ));
        }
    }
    lines.push((String::new(), dim));
    let mut cursor = None;
    match input {
        Some((text, save)) => {
            let hint = if save { "新建会话" } else { "快速连接" };
            let prefix = format!(" {hint}: ");
            let row = lines.len();
            cursor = Some((prefix.chars().count() + text.chars().count(), row, true));
            lines.push((format!("{prefix}{text}_"), accent));
            lines.push((" Enter 连接 · Esc 取消".into(), dim));
        }
        None => lines.push((
            " ↑↓ 选择 · Enter 连接 · N 新建会话 · Q 快速连接 · Esc 退出".into(),
            dim,
        )),
    }

    for (row, (text, fg)) in lines.into_iter().enumerate() {
        if row >= rows {
            break;
        }
        let selected = !sessions.is_empty() && row == list_start + sel;
        let (fg, bg) = if selected {
            (term::DEFAULT_BG, hl_bg)
        } else {
            (fg, term::DEFAULT_BG)
        };
        for (col, ch) in text.chars().enumerate() {
            if col >= cols {
                break;
            }
            cells.push(term::DrawCell {
                col,
                row,
                ch,
                fg,
                bg,
                bold: selected,
                wide: false,
            });
        }
    }
    (cells, cursor)
}

#[cfg(test)]
mod welcome_tests {
    use super::*;

    fn s(name: &str, host: &str) -> sessions::SavedSession {
        sessions::SavedSession {
            id: name.into(),
            name: name.into(),
            host: host.into(),
            port: 22,
            username: "u".into(),
            auth: Default::default(),
        }
    }

    fn row_text(cells: &[term::DrawCell], row: usize) -> String {
        let mut v: Vec<(usize, char)> = cells
            .iter()
            .filter(|c| c.row == row)
            .map(|c| (c.col, c.ch))
            .collect();
        v.sort();
        v.into_iter().map(|(_, c)| c).collect()
    }

    /// 列表按行输出，选中行（sel=1）反色高亮。
    #[test]
    fn list_renders_and_highlights_selected() {
        let list = [s("alpha", "10.0.0.1"), s("beta", "10.0.0.2")];
        let (cells, cursor) = welcome_cells(&list, 1, None, None, 80, 24);
        assert!(cursor.is_none());
        // 第 0 行是标题
        assert!(row_text(&cells, 0).contains("myssh-rs"));
        // 列表从第 2 行开始：alpha 第 2 行、beta 第 3 行
        assert!(row_text(&cells, 2).contains("alpha"));
        assert!(row_text(&cells, 3).contains("beta"));
        // beta 行反色（bg=高亮色），alpha 行不反色
        let hl = |row: usize| {
            cells
                .iter()
                .find(|c| c.row == row && c.ch != ' ')
                .map(|c| (c.bg, c.bold))
                .unwrap()
        };
        assert_eq!(hl(3).0, Rgb { r: 0x30, g: 0x50, b: 0x80 });
        assert!(hl(3).1);
        assert_eq!(hl(2).0, term::DEFAULT_BG);
        assert!(!hl(2).1);
    }

    /// notice 会把列表整体下移两行，高亮仍落在正确行。
    #[test]
    fn notice_shifts_list_down() {
        let list = [s("alpha", "10.0.0.1")];
        let (cells, _) = welcome_cells(&list, 0, Some("连接失败"), None, 80, 24);
        assert!(row_text(&cells, 2).contains("连接失败"));
        assert!(row_text(&cells, 4).contains("alpha"));
        let hl_row = cells
            .iter()
            .find(|c| c.bg == (Rgb { r: 0x30, g: 0x50, b: 0x80 }))
            .map(|c| c.row)
            .unwrap();
        assert_eq!(hl_row, 4);
    }

    /// 空列表时给出提示，不产生高亮。
    #[test]
    fn empty_list_shows_hint_without_highlight() {
        let (cells, _) = welcome_cells(&[], 0, None, None, 80, 24);
        assert!(row_text(&cells, 2).contains("还没有保存的会话"));
        assert!(!cells.iter().any(|c| c.bold));
    }

    /// 输入模式：光标落在输入框末尾，行号在列表之后。
    #[test]
    fn input_cursor_at_end_of_prefix_and_text() {
        let list = [s("alpha", "10.0.0.1")];
        let (cells, cursor) = welcome_cells(&list, 0, None, Some(("root@h", false)), 80, 24);
        // 标题(0) 空行(1) 列表(2) 空行(3) → 输入行 4
        let (cx, cy, vis) = cursor.expect("输入模式应有光标");
        assert_eq!(cy, 4);
        assert!(vis);
        let line = row_text(&cells, 4);
        assert!(line.contains("快速连接: root@h"));
        // 光标 x = 前缀 " 快速连接: " 的字符数 + 文本长度
        assert_eq!(cx, " 快速连接: ".chars().count() + "root@h".chars().count());
    }
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = Window::default_attributes()
            .with_title("myssh-rs")
            .with_inner_size(PhysicalSize::new(1200, 760));
        let window = match event_loop.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(e) => {
                log::error!("创建窗口失败: {e}");
                event_loop.exit();
                return;
            }
        };

        // 字体：优先等宽字体。crossfont 的字体族名必须真实存在（Windows 上
        // "monospace" 不是真实族名会报 not found），按平台列候选依次尝试。
        let size: f32 = std::env::var("MYSSH_FONT_SIZE")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(14.0);

        // 依次尝试候选字体，第一个加载成功就用它（用户指定字体时不回退）
        let candidates: Vec<String> = match std::env::var("MYSSH_FONT") {
            Ok(f) => vec![f],
            Err(_) if cfg!(windows) => vec![
                "Consolas".into(),
                "Cascadia Mono".into(),
                "Lucida Console".into(),
                "Courier New".into(),
            ],
            Err(_) => vec![
                "DejaVu Sans Mono".into(),
                "Liberation Mono".into(),
                "Noto Sans Mono".into(),
                "monospace".into(),
            ],
        };
        let mut last_err = None;
        let mut renderer_opt = None;
        for fam in &candidates {
            match Renderer::new(window.clone(), fam, size) {
                Ok(r) => {
                    log::info!("字体: {fam}");
                    renderer_opt = Some(r);
                    break;
                }
                Err(e) => {
                    log::warn!("字体 {fam} 加载失败: {e:#}");
                    last_err = Some(e);
                }
            }
        }
        let renderer = match renderer_opt {
            Some(r) => r,
            None => {
                log::error!("所有候选字体都加载失败: {:#}", last_err.map(|e| e.to_string()).unwrap_or_default());
                event_loop.exit();
                return;
            }
        };
        self.renderer = Some(renderer);
        self.window = Some(window);

        // 连 SSH。CLI 给了参数就直接连，否则留在 Welcome 页等用户选会话。
        // 失败时把错误画出来，窗口不关，方便看原因。
        let params = self.params.take();
        self.sync_size();
        self.dirty = true;
        if let Some(w) = &self.window {
            w.request_redraw();
        }
        if let Some(params) = params {
            self.connect(params);
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => {
                if let Some(tx) = &self.cmd_tx {
                    let _ = tx.send(ssh::Cmd::Close);
                }
                event_loop.exit();
            }
            WindowEvent::Resized(size) => {
                if let Some(r) = self.renderer.as_mut() {
                    if let Err(e) = r.resize(size.width, size.height) {
                        log::error!("resize 失败: {e}");
                    }
                }
                self.sync_size();
                self.dirty = true;
            }
            WindowEvent::ModifiersChanged(m) => {
                self.modifiers = m.state();
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if event.state != ElementState::Pressed {
                    return;
                }
                // 全局：Ctrl+N 新建会话，Alt+Q 快速连接（对标 myssh-wails）
                let alt = self.modifiers.alt_key();
                let ctrl = self.modifiers.control_key();
                if let Key::Character(c) = &event.logical_key {
                    if alt && !ctrl && c.eq_ignore_ascii_case("q") {
                        self.input_pending = true;
                        self.input_save = false;
                        self.input.clear();
                        if self.mode == Mode::Welcome {
                            self.dirty = true;
                        }
                        return;
                    }
                    if ctrl && !alt && c.eq_ignore_ascii_case("n") {
                        self.input_pending = true;
                        self.input_save = true;
                        self.input.clear();
                        if self.mode == Mode::Welcome {
                            self.dirty = true;
                        }
                        return;
                    }
                }

                if self.mode == Mode::Welcome {
                    self.welcome_key(&event, event_loop);
                    return;
                }

                // Ctrl+W：关会话回欢迎页
                if ctrl
                    && !self.modifiers.shift_key()
                    && matches!(&event.logical_key, Key::Character(c) if c.eq_ignore_ascii_case("w"))
                {
                    self.back_to_welcome();
                    return;
                }
                // 剪贴板快捷键：Ctrl+C 有选区时复制（无选区时发 ^C 中断）
                // Ctrl+V 粘贴，Ctrl+Shift+C 强制复制，Ctrl+Shift+V 只粘文字。
                if self.handle_clipboard_shortcut(&event) {
                    return;
                }
                let bytes = key_to_bytes(&event, self.modifiers);
                if !bytes.is_empty() {
                    self.send_key(bytes);
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let lines = match delta {
                    MouseScrollDelta::LineDelta(_, y) => y as i32,
                    MouseScrollDelta::PixelDelta(PhysicalPosition { y, .. }) => (y / 20.0) as i32,
                };
                if lines != 0 {
                    self.terminal.scroll(lines * 3);
                    self.dirty = true;
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.last_cursor_pos = (position.x, position.y);
                if self.mouse_down {
                    // 拖动中：更新选区终点（像素 → cell 坐标）
                    if let Some((cw, ch)) = self.renderer.as_ref().map(|r| r.cell_size()) {
                        let (cw, ch) = (cw.max(1), ch.max(1));
                        let col = (position.x as usize) / cw as usize;
                        let row = (position.y as usize) / ch as usize;
                        if let Some((ac, ar)) = self.mouse_anchor {
                            self.terminal.set_selection(ac, ar, col, row);
                            self.dirty = true;
                        }
                    }
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                // 左键：按下设选区起点，拖动中更新，松开保留选区
                if button == winit::event::MouseButton::Left {
                    match state {
                        ElementState::Pressed => {
                            if let Some((cw, ch)) = self.renderer.as_ref().map(|r| r.cell_size()) {
                                let (cw, ch) = (cw.max(1), ch.max(1));
                                // 用缓存的最新光标位置；CursorMoved 事件先到
                                //（这里用物理坐标换算，若 CursorMoved 未触发则取 0,0）
                                // 简化：用上一次 CursorMoved 的位置存到 self 里
                                let pos = self.last_cursor_pos;
                                let col = (pos.0 as usize) / cw as usize;
                                let row = (pos.1 as usize) / ch as usize;
                                self.mouse_anchor = Some((col, row));
                                self.mouse_down = true;
                                self.terminal.clear_selection();
                                self.dirty = true;
                            }
                        }
                        ElementState::Released => {
                            self.mouse_down = false;
                            // 保留选区，Ctrl+C 可复制
                        }
                    }
                } else if button == winit::event::MouseButton::Middle
                    && state == ElementState::Released
                {
                    // 中键粘贴（X11 习惯）：有选区先复制选区再粘，否则粘剪贴板
                    if self.terminal.selection().is_some() {
                        self.copy_selection();
                    }
                    self.paste_text();
                }
            }
            WindowEvent::RedrawRequested => {
                self.handle_ssh_events();
                if self.dirty {
                    // 先把要画的数据取出来（Welcome 模式要读 self 的字段），再借 renderer
                    let (cells, cursor, selection) = if self.mode == Mode::Welcome {
                        let (c, cur) = self.welcome_cells();
                        (c, cur, None)
                    } else {
                        let sel = self.terminal.selection();
                        (self.terminal.cells(), self.terminal.cursor(), sel)
                    };
                    if let Some(r) = self.renderer.as_mut() {
                        if let Err(e) = r.draw(&cells, cursor, selection) {
                            log::error!("绘制失败: {e}");
                        }
                    }
                    self.dirty = false;
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, _event_loop: &ActiveEventLoop) {
        // SSH 有新数据就重绘。用 request_redraw 而不是定时轮询：
        // 没数据时事件循环真睡眠，CPU 占用为 0。
        self.handle_ssh_events();
        if self.dirty {
            if let Some(w) = &self.window {
                w.request_redraw();
            }
        }
    }
}

/// 把 winit 按键事件翻译成终端要的字节序列。
///
/// 只覆盖常用键；完整实现（Alt 组合、应用键区模式、Kitty 协议）
/// 等真用起来再补。
fn key_to_bytes(event: &winit::event::KeyEvent, mods: ModifiersState) -> Vec<u8> {
    let ctrl = mods.control_key();
    match &event.logical_key {
        Key::Named(named) => match named {
            NamedKey::Enter => b"\r".to_vec(),
            NamedKey::Backspace => vec![0x7f],
            NamedKey::Tab => b"\t".to_vec(),
            NamedKey::Escape => vec![0x1b],
            NamedKey::ArrowUp => b"\x1b[A".to_vec(),
            NamedKey::ArrowDown => b"\x1b[B".to_vec(),
            NamedKey::ArrowRight => b"\x1b[C".to_vec(),
            NamedKey::ArrowLeft => b"\x1b[D".to_vec(),
            NamedKey::Home => b"\x1b[H".to_vec(),
            NamedKey::End => b"\x1b[F".to_vec(),
            NamedKey::PageUp => b"\x1b[5~".to_vec(),
            NamedKey::PageDown => b"\x1b[6~".to_vec(),
            NamedKey::Delete => b"\x1b[3~".to_vec(),
            NamedKey::Insert => b"\x1b[2~".to_vec(),
            NamedKey::F1 => b"\x1bOP".to_vec(),
            NamedKey::F2 => b"\x1bOQ".to_vec(),
            NamedKey::F3 => b"\x1bOR".to_vec(),
            NamedKey::F4 => b"\x1bOS".to_vec(),
            NamedKey::F5 => b"\x1b[15~".to_vec(),
            NamedKey::F6 => b"\x1b[17~".to_vec(),
            NamedKey::F7 => b"\x1b[18~".to_vec(),
            NamedKey::F8 => b"\x1b[19~".to_vec(),
            NamedKey::F9 => b"\x1b[20~".to_vec(),
            NamedKey::F10 => b"\x1b[21~".to_vec(),
            NamedKey::F11 => b"\x1b[23~".to_vec(),
            NamedKey::F12 => b"\x1b[24~".to_vec(),
            _ => Vec::new(),
        },
        Key::Character(s) => {
            let mut out = Vec::new();
            for ch in s.chars() {
                if ctrl {
                    // Ctrl+A..Z → 0x01..0x1a
                    let lower = ch.to_ascii_lowercase();
                    if lower.is_ascii_lowercase() {
                        out.push((lower as u8) - b'a' + 1);
                        continue;
                    }
                }
                let mut buf = [0u8; 4];
                out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
            }
            out
        }
        _ => Vec::new(),
    }
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    // 参数：myssh-rs [<user>@<host> [-p port] [-i key] [-W password]]
    // 不带参数启动 → 进会话列表（Welcome 页），Ctrl+N 新建 / Alt+Q 快速连接。
    let mut args = std::env::args().skip(1);
    let target = args.next();

    let mut port = 22u16;
    let mut key_path = None;
    let mut password = None;
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "-p" => port = args.next().context("-p 需要端口号")?.parse()?,
            "-i" => key_path = args.next(),
            "-W" => password = args.next(),
            other => anyhow::bail!("未知参数 {other}"),
        }
    }

    // 给了目标就直接连；没给（双击 exe）就停在 Welcome
    let params = match target {
        Some(target) => {
            let (user, host) = match target.split_once('@') {
                Some((u, h)) => (u.to_string(), h.to_string()),
                None => ("root".to_string(), target.clone()),
            };
            Some(ssh::ConnectParams {
                host,
                port,
                user,
                password,
                key_path,
                // 默认启用主机密钥 TOFU，存到用户目录（Windows 上是 %APPDATA%/myssh-rs）。
                // 设 MYSSH_NO_KNOWN_HOSTS=1 可关闭（仅开发用）。
                known_hosts: if std::env::var("MYSSH_NO_KNOWN_HOSTS").is_ok() {
                    None
                } else {
                    default_known_hosts()
                },
            })
        }
        None => None,
    };

    let event_loop = EventLoop::<UserEvent>::with_user_event().build()?;
    // 只在有事件时醒来，空闲不烧 CPU
    event_loop.set_control_flow(ControlFlow::Wait);
    let mut app = App::new(params)?;
    event_loop.run_app(&mut app)?;
    Ok(())
}

/// known_hosts 默认路径：Linux 用 $XDG_DATA_HOME/myssh-rs/known_hosts，
/// Windows 用 %APPDATA%/myssh-rs/known_hosts（不污染系统 ~/.ssh/known_hosts）。
fn default_known_hosts() -> Option<std::path::PathBuf> {
    let base = if cfg!(target_os = "windows") {
        std::env::var("APPDATA").ok().map(std::path::PathBuf::from)
    } else {
        std::env::var("XDG_DATA_HOME")
            .ok()
            .map(std::path::PathBuf::from)
            .or_else(|| std::env::var("HOME").ok().map(|h| std::path::PathBuf::from(h).join(".local/share")))
    }?;
    Some(base.join("myssh-rs").join("known_hosts"))
}
