# myssh-rs

Rust + GPU 自绘的 SSH 终端。对标 SecureCRT 的资源占用，单进程、无 WebView、无 JS 运行时。

## 为什么重写

Go 版 `myssh-wails` 用 Wails（Go 后端 + WebView2 + React/xterm）。功能完整，但架构决定了内存基线：

| | myssh-wails (Wails) | myssh-rs |
|---|---|---|
| 进程模型 | 1 Go 进程 + 3~5 个 msedgewebview2 子进程 | 1 个进程 |
| 渲染 | Chromium 合成 → Skia → GPU | 直接写像素 buffer → wgpu |
| 终端语义 | xterm.js (JS) | alacritty_terminal (Rust) |
| 内存基线 | 150~250 MB | 待测（目标 < 80 MB） |
| 启动 | 1.5~3 s | 待测（目标 < 0.3 s） |
| 依赖 | 需 Edge WebView2 Runtime | 无 |

内存追不平 SecureCRT 的 40 MB（Rust 有 GC-free 但仍带 allocator 和 runtime 开销），但 CPU 和延迟可以更好。

## 架构

```
┌──────────────────────────────────────────┐
│ 主线程（winit 事件循环）                  │
│  键盘 → ssh::Cmd                          │
│  ssh::Event → term::Terminal → 渲染       │
└──────────────┬───────────────────────────┘
               │ mpsc channel
┌──────────────▼───────────────────────────┐
│ tokio 运行时（2 worker）                  │
│  russh 连接 / PTY / 双向数据流            │
└──────────────────────────────────────────┘
```

| 模块 | 职责 |
|---|---|
| `ssh.rs` | russh 连接、认证、PTY 请求、shell、双向数据流 |
| `term.rs` | alacritty_terminal 封装：喂字节、读格子、光标、滚动 |
| `font.rs` | crossfont 光栅化 → 2048×2048 字形图集（shelf 打包） |
| `renderer.rs` | CPU 合成整帧 → `pixels`（wgpu）上传显示 |
| `main.rs` | winit 事件循环、键位映射、脏标记重绘 |

## 构建

```bash
cargo build --release
# 产物：target/release/myssh-rs
```

系统依赖（Linux）：`fontconfig`、`freetype2`、`xkbcommon`（通常已装）。

首次编译约 6~10 分钟（wgpu 是大头）。

## 用法

```bash
myssh-rs <user>@<host> [-p 端口] [-i 私钥路径] [-W 密码]

# 例子
myssh-rs root@192.168.18.1
myssh-rs test@192.168.18.130 -i ~/.ssh/id_rsa
```

环境变量：

| 变量 | 默认 | 说明 |
|---|---|---|
| `MYSSH_FONT` | `monospace` | 字体族名 |
| `MYSSH_FONT_SIZE` | `14` | 字号（pt） |

## 已实现的键

`Enter` `Backspace` `Tab` `Esc` `↑↓←→` `Home` `End` `PgUp` `PgDn` `Delete` `Insert` `F1~F12` `Ctrl+A~Z`、可打印字符（含中文）。

滚轮 = 滚回滚区（×3 行/格）。

## 已知限制

- **主机密钥不校验**：`ssh.rs` 的 `check_server_key` 直接返回 `true`。接 known_hosts 之前不要连不可信的主机。
- **CPU 合成整帧**：1080p@60 约 120 MB/s 带宽，PCIe 无压力，但没到 alacritty 的"每字形一个 GPU quad"。真掉帧再改 GPU 管线。
- **无选择/复制/粘贴**：xterm 有，这里还没做。
- **无多窗格/标签页**：当前一次只连一台。
- **无 ZMODEM**：Go 版有，这里没有。
- **Alt 组合键**：只做了 `Ctrl+A~Z`，`Alt+` 系列没实现。
- **中文宽字符**：alacritty 支持，但字体图集里可能取不到 CJK 字形（依赖 crossfont 的回退链）。

## 性能说明

- **空闲零 CPU**：`ControlFlow::Wait` + 脏标记，没数据时事件循环真睡眠。
- **合并窗口**：目前是"收到就重绘"，没有像 Go 版那样做 8ms 合并。如果高速输出时掉帧，加合并窗口即可（改动在 `about_to_wait`）。
- **回滚 2000 行**：`term.rs` 的 `Config { scrolling_history: 2000 }`。
