# 会话管理设计（阶段 1b，对标 myssh-wails）

myssh-wails 的会话能力（`frontend/src/`）：
- **新建会话**：主机/端口/用户/认证（密码/私钥/SSH Agent）
- **快速连接** Alt+Q：输入 `user@host[:port]` 直接连
- **会话列表**：保存的会话，双击连接、右键编辑/删除
- **凭据**：密码用 DPAPI 加密存盘（Windows），避免明文

## myssh-rs 实现方案（自绘 UI，无 DOM）

myssh-rs 是纯 Rust + winit 自绘，没有 xterm/React。需要自己画：
- **欢迎页/会话列表**：启动时（无 `-c` 参数）显示列表
- **新建会话表单**：文本输入框 + 按钮
- **快速连接**：顶部输入框（Alt+Q 呼出）

### 状态机
```
AppState::Welcome(WelcomeState)   // 会话列表
AppState::QuickConnect(InputState) // Alt+Q 快速连接输入
AppState::Terminal(TermState)     // 已连接，当前终端
```

### 数据
```rust
struct SavedSession {
    name: String,
    host: String,
    port: u16,
    user: String,
    auth: AuthKind,       // Password(String) | Key(PathBuf) | Agent
}
```
存储：`~/.config/myssh-rs/sessions.json`（Linux）/ `%APPDATA%\myssh-rs\sessions.json`（Windows）。
密码字段：Windows 用 DPAPI 加密；非 Windows 先明文+警告（后续补）。

### 渲染
复用现有 `renderer`，但 Welcome/QuickConnect 模式画文本行 + 输入框高亮。
鼠标点击列表项选择，双击连接。

### 输入
- Welcome：方向键选会话，Enter 连接，N 新建，Esc 关闭
- QuickConnect：输入 `user@host:port`，Enter 连，Esc 取消

## 与现有 main.rs 的接入
`App` 加 `state: AppState`。`resumed()` 时若 `params` 是 CLI 直接给的则进 Terminal，
否则进 Welcome。`window_event` 按 state 分发。

## 工作量估计
约 600-800 行 Rust（状态机 + 两个页面的渲染 + 输入 + 存储）。
放阶段 1b，等选区/剪贴板（阶段 1）编译验证后再做。
