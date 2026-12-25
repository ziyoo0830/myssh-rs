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
mod ssh;
mod term;

use anyhow::{Context, Result};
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

struct App {
    params: ssh::ConnectParams,
    window: Option<Arc<Window>>,
    renderer: Option<Renderer>,
    terminal: term::Terminal,
    cmd_tx: Option<tokio::sync::mpsc::UnboundedSender<ssh::Cmd>>,
    evt_rx: Option<tokio::sync::mpsc::UnboundedReceiver<ssh::Event>>,
    runtime: tokio::runtime::Runtime,
    modifiers: ModifiersState,
    /// 有脏标记才重绘，空闲时不烧 CPU
    dirty: bool,
}

impl App {
    fn new(params: ssh::ConnectParams) -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        Ok(Self {
            params,
            window: None,
            renderer: None,
            terminal: term::Terminal::new(80, 24),
            cmd_tx: None,
            evt_rx: None,
            runtime,
            modifiers: ModifiersState::empty(),
            dirty: true,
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

        // 字体：优先等宽字体，找不到 crossfont 会回落到系统默认
        let family = std::env::var("MYSSH_FONT").unwrap_or_else(|_| "monospace".to_string());
        let size: f32 = std::env::var("MYSSH_FONT_SIZE")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(14.0);

        let renderer = match Renderer::new(window.clone(), &family, size) {
            Ok(r) => r,
            Err(e) => {
                log::error!("渲染器初始化失败: {e:#}");
                event_loop.exit();
                return;
            }
        };
        self.renderer = Some(renderer);
        self.window = Some(window);

        // 连 SSH。失败时把错误画到终端里，窗口不关，方便看原因。
        let params = ssh::ConnectParams {
            host: self.params.host.clone(),
            port: self.params.port,
            user: self.params.user.clone(),
            password: self.params.password.clone(),
            key_path: self.params.key_path.clone(),
        };
        let handle = self.runtime.handle().clone();
        let connect_result = self
            .runtime
            .block_on(async { ssh::spawn(params, &handle).await });

        match connect_result {
            Ok((tx, rx)) => {
                self.cmd_tx = Some(tx);
                self.evt_rx = Some(rx);
            }
            Err(e) => {
                // 建连失败：仍需给 UI 一个可用的通道对，
                // 否则后续 sync_size/send_key 会 panic。
                let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
                let (_etx, erx) = tokio::sync::mpsc::unbounded_channel();
                self.cmd_tx = Some(tx);
                self.evt_rx = Some(erx);
                drop(rx);
                self.terminal
                    .feed(format!("\x1b[31m连接失败：{e:#}\x1b[0m\r\n").as_bytes());
            }
        }
        self.sync_size();
        self.dirty = true;
        if let Some(w) = &self.window {
            w.request_redraw();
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
            WindowEvent::MouseInput { state, button, .. } => {
                // 中键粘贴留给后续版本
                let _ = (state, button);
            }
            WindowEvent::RedrawRequested => {
                self.handle_ssh_events();
                if self.dirty {
                    if let Some(r) = self.renderer.as_mut() {
                        let cells = self.terminal.cells();
                        let cursor = self.terminal.cursor();
                        if let Err(e) = r.draw(&cells, cursor) {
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

    // 参数：myssh-rs <user>@<host> [-p port] [-i key] [-W password]
    let mut args = std::env::args().skip(1);
    let target = args
        .next()
        .context("用法：myssh-rs <user>@<host> [-p 端口] [-i 私钥路径] [-W 密码]")?;
    let (user, host) = target
        .split_once('@')
        .map(|(u, h)| (u.to_string(), h.to_string()))
        .unwrap_or_else(|| ("root".to_string(), target.clone()));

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

    let params = ssh::ConnectParams {
        host,
        port,
        user,
        password,
        key_path,
    };

    let event_loop = EventLoop::<UserEvent>::with_user_event().build()?;
    // 只在有事件时醒来，空闲不烧 CPU
    event_loop.set_control_flow(ControlFlow::Wait);
    let mut app = App::new(params)?;
    event_loop.run_app(&mut app)?;
    Ok(())
}
