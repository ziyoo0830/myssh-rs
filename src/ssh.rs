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
}

struct Client;

impl client::Handler for Client {
    type Error = russh::Error;

    /// 生产环境必须比对 known_hosts，这里先接受所有密钥。
    ///
    /// shortcut: 不做主机密钥校验，MITM 风险；接 known_hosts 前不要用于生产。
    async fn check_server_key(
        &mut self,
        _key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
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
    let mut handle = client::connect(cfg, addr.as_str(), Client)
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
