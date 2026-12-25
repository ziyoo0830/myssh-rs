//! SSH 会话：连接、认证、PTY、双向数据流。
//!
//! 线程模型：
//!   一个 tokio 运行时跑所有 SSH I/O；UI 线程只通过两个 channel 与它交互。
//!   远端输出 → mpsc → UI 线程喂给终端状态机
//!   UI 按键   → mpsc → tokio 写进 channel
//!
//! 为什么不在 UI 线程里做 I/O：阻塞一帧就是掉一帧，终端会卡。

use anyhow::{bail, Context, Result};
use russh::client::{self};
use russh::keys::*;
use russh::{ChannelMsg, Disconnect};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

/// 从 UI 发往 SSH 任务的指令。
pub enum Cmd {
    /// 键盘输入
    Data(Vec<u8>),
    /// 窗口尺寸变化
    Resize { cols: u32, rows: u32 },
    /// 主动断开
    Close,
}

/// 从 SSH 任务发往 UI 的事件。
pub enum Event {
    /// 远端输出
    Data(Vec<u8>),
    /// 连接已断开
    Closed { reason: String },
}

pub struct ConnectParams {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: Option<String>,
    /// 私钥路径；与 password 二选一
    pub key_path: Option<String>,
    /// known_hosts 文件；None 表示关闭主机密钥校验（仅开发用）
    pub known_hosts: Option<std::path::PathBuf>,
}

/// SSH 连接处理器。持有 known_hosts 信息做 TOFU（首次信任、变化拒绝）。
struct Client {
    known_hosts: Option<std::path::PathBuf>,
    host: String,
    port: u16,
}

impl client::Handler for Client {
    type Error = russh::Error;

    /// 主机密钥 TOFU（Trust On First Use）：
    /// - 首次见到该 host:port 的密钥 → 记入 known_hosts，接受
    /// - 已记录且一致 → 接受
    /// - 已记录但不一致（密钥变化，可能 MITM）→ 拒绝并告警
    async fn check_server_key(
        &mut self,
        key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let Some(path) = &self.known_hosts else {
            return Ok(true); // 未启用校验（仅开发）
        };
        use russh::keys::PublicKeyBase64;
        let fp = key.public_key().public_key_base64();
        let marker = format!("[{}]:{} ", self.host, self.port);
        let line = format!("{marker}{fp}");
        let existing = match std::fs::read_to_string(path) {
            Ok(s) => s,
            Err(_) => String::new(),
        };
        if existing.lines().any(|l| l == line) {
            return Ok(true); // 一致，通过
        }
        let same_host_other_key = existing
            .lines()
            .any(|l| l.starts_with(&marker) && l != line);
        if same_host_other_key {
            // 密钥变了：拒绝，防中间人
            log::error!(
                "[安全] 主机 {}:{} 的密钥已变化，已拒绝连接（known_hosts: {}）。\
                 若确认为重装系统，请删除该行后重试。",
                self.host,
                self.port,
                path.display()
            );
            return Ok(false);
        }
        // 首次：TOFU 记录（先确保目录存在）
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let mut s = existing;
        if !s.is_empty() && !s.ends_with('\n') {
            s.push('\n');
        }
        s.push_str(&line);
        s.push('\n');
        if let Err(e) = std::fs::write(path, s) {
            log::warn!("写入 known_hosts 失败: {e}");
        }
        Ok(true)
    }
}

/// 建立连接并打开交互式 shell，返回 (指令发送端, 事件接收端)。
///
/// 真正的 I/O 跑在调用方提供的 tokio 运行时上。
pub async fn spawn(
    params: ConnectParams,
    runtime: &tokio::runtime::Handle,
) -> Result<(mpsc::UnboundedSender<Cmd>, mpsc::UnboundedReceiver<Event>)> {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<Cmd>();
    let (evt_tx, evt_rx) = mpsc::unbounded_channel::<Event>();

    // 先同步建连：失败要立刻反馈给调用方，不能悄悄吞掉。
    let mut cfg = client::Config::default();
    cfg.inactivity_timeout = Some(Duration::from_secs(60 * 60));
    let cfg = Arc::new(cfg);

    let addr = format!("{}:{}", params.host, params.port);
    let client = Client {
        known_hosts: params.known_hosts.clone(),
        host: params.host.clone(),
        port: params.port,
    };
    let mut handle = client::connect(cfg, addr.as_str(), client)
        .await
        .with_context(|| format!("连接 {addr} 失败"))?;

    // 认证：优先私钥，其次密码
    if let Some(key_path) = &params.key_path {
        let key = load_secret_key(key_path, None)
            .with_context(|| format!("读取私钥 {key_path} 失败"))?;
        let res = handle
            .authenticate_publickey(
                params.user.clone(),
                PrivateKeyWithHashAlg::new(
                    Arc::new(key),
                    handle.best_supported_rsa_hash().await?.flatten(),
                ),
            )
            .await?;
        if !res.success() {
            bail!("私钥认证失败");
        }
    } else if let Some(pw) = &params.password {
        let res = handle
            .authenticate_password(params.user.clone(), pw.clone())
            .await?;
        if !res.success() {
            bail!("密码认证失败");
        }
    } else {
        bail!("需要私钥或密码");
    }

    let mut channel = handle.channel_open_session().await?;
    // 初始尺寸：UI 建立后会用 Resize 指令纠正
    channel
        .request_pty(false, "xterm-256color", 80, 24, 0, 0, &[])
        .await?;
    channel.request_shell(true).await?;

    let tx = evt_tx.clone();
    runtime.spawn(async move {
        let mut cmd_rx = cmd_rx;
        loop {
            tokio::select! {
                Some(cmd) = cmd_rx.recv() => match cmd {
                    Cmd::Data(bytes) => {
                        if channel.data(&bytes[..]).await.is_err() {
                            let _ = tx.send(Event::Closed { reason: "写入失败".into() });
                            break;
                        }
                    }
                    Cmd::Resize { cols, rows } => {
                        // 尺寸请求失败不影响会话，忽略即可
                        let _ = channel.window_change(cols, rows, 0, 0).await;
                    }
                    Cmd::Close => {
                        let _ = channel.eof().await;
                        break;
                    }
                },
                Some(msg) = channel.wait() => match msg {
                    ChannelMsg::Data { data } => {
                        if tx.send(Event::Data(data.to_vec())).is_err() {
                            break; // UI 已关闭
                        }
                    }
                    ChannelMsg::ExtendedData { data, .. } => {
                        if tx.send(Event::Data(data.to_vec())).is_err() {
                            break;
                        }
                    }
                    ChannelMsg::ExitStatus { exit_status } => {
                        let _ = tx.send(Event::Closed {
                            reason: format!("远端退出（{exit_status}）"),
                        });
                        break;
                    }
                    ChannelMsg::Eof | ChannelMsg::Close => {
                        let _ = tx.send(Event::Closed { reason: "连接已关闭".into() });
                        break;
                    }
                    _ => {}
                },
                else => break,
            }
        }
        let _ = handle
            .disconnect(Disconnect::ByApplication, "", "en")
            .await;
    });

    Ok((cmd_tx, evt_rx))
}
