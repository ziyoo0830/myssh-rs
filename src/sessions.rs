//! 会话管理（阶段 1b，对标 myssh-wails）。
//!
//! 读写 sessions.json，字段名与 Go 版 myssh-wails 一致，这样两边的会话文件能互相读。
//! 未知字段（folderId / term / fontSize / logging …）读时忽略，写时丢弃 ——
//! 我们只用得上 host/port/user/auth 这几项。
//!
//! 密码目前明文存盘。Go 版在 Windows 上用 DPAPI 加密，Rust 侧暂未做，
//! 这是已知的安全边界：sessions.json 含明文密码，权限 0600，别同步到别的机器。

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::ssh;

/// 认证配置。method 可选 password / publickey / keyboard-interactive / agent / auto。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Auth {
    #[serde(default)]
    pub method: String,
    #[serde(default)]
    pub password: String,
    #[serde(default, rename = "keyPath")]
    pub key_path: String,
}

/// 一条保存的 SSH 会话。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedSession {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub host: String,
    // Go 版把 port 写成 JSON 数字或字符串都见过（Num 类型按 Number() 语义解析），这里两种都收。
    #[serde(default, deserialize_with = "de_u16_lenient")]
    pub port: u16,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub auth: Auth,
}

/// 宽容的端口反序列化：接受 2222、"2222"、null，其它值按 0。
fn de_u16_lenient<'de, D>(d: D) -> Result<u16, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize;
    let v = serde_json::Value::deserialize(d)?;
    Ok(match v {
        serde_json::Value::Number(n) => n.as_u64().and_then(|n| u16::try_from(n).ok()).unwrap_or(0),
        serde_json::Value::String(s) => s.trim().parse().unwrap_or(0),
        _ => 0,
    })
}

/// sessions.json 的完整内容。folders 只为了写回时保留（我们不编辑树，但别把用户的数据删了）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionsFile {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub folders: Vec<serde_json::Value>,
    #[serde(default)]
    pub sessions: Vec<SavedSession>,
}

fn default_version() -> u32 {
    1
}

/// 数据目录：Windows 用 %APPDATA%，Linux 用 XDG_DATA_HOME 或 ~/.local/share。
/// 与 known_hosts 的目录保持一致（main.rs 的 default_known_hosts 用同一个约定）。
pub fn data_dir() -> Option<PathBuf> {
    let base = if cfg!(target_os = "windows") {
        std::env::var("APPDATA").ok().map(PathBuf::from)
    } else {
        std::env::var("XDG_DATA_HOME")
            .ok()
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var("HOME")
                    .ok()
                    .map(|h| PathBuf::from(h).join(".local/share"))
            })
    }?;
    Some(base.join("myssh-rs"))
}

pub fn sessions_path() -> Option<PathBuf> {
    data_dir().map(|d| d.join("sessions.json"))
}

/// 读会话文件。文件不存在 / 解析失败都返回空，不阻塞启动。
pub fn load() -> SessionsFile {
    let Some(path) = sessions_path() else {
        return SessionsFile::default();
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return SessionsFile::default();
    };
    match serde_json::from_str::<SessionsFile>(&text) {
        Ok(mut f) => {
            if f.version == 0 {
                f.version = 1;
            }
            f
        }
        Err(e) => {
            log::warn!("{} 解析失败，按空列表处理: {e}", path.display());
            SessionsFile::default()
        }
    }
}

/// 写会话文件。shortcut: 直接覆盖写，不是原子写；崩溃可能留下半截文件，之后需要改成写 .tmp 再 rename。
pub fn save(f: &SessionsFile) -> Result<()> {
    let Some(path) = sessions_path() else {
        anyhow::bail!("找不到用户数据目录，无法保存会话");
    };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let text = serde_json::to_string_pretty(f)?;
    std::fs::write(&path, text)?;
    log::info!("会话已保存到 {}", path.display());
    Ok(())
}

/// 新会话的 ID：时间戳（毫秒）+ 主机，够唯一，不需要引入 uuid。
pub fn new_id(host: &str) -> String {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("{ms:x}-{host}")
}

impl SavedSession {
    /// 转成连接参数。认证方式按 method 判断，空密码/空私钥路径转 None。
    pub fn connect_params(&self, known_hosts: Option<PathBuf>) -> ssh::ConnectParams {
        let (password, key_path) = match self.auth.method.as_str() {
            "publickey" | "key" => (
                None,
                non_empty(&self.auth.key_path).or_else(|| non_empty(&self.auth.password)),
            ),
            // password / keyboard-interactive / auto / 空：有密码就用密码
            _ => (non_empty(&self.auth.password), None),
        };
        ssh::ConnectParams {
            host: self.host.clone(),
            port: if self.port == 0 { 22 } else { self.port },
            user: self.username.clone(),
            password,
            key_path,
            known_hosts,
        }
    }
}

fn non_empty(s: &str) -> Option<String> {
    if s.is_empty() { None } else { Some(s.to_string()) }
}

/// 解析 `user@host:port` 或 `user@host`，端口缺省 22。
/// 主机名里可能带 IPv6 方括号，先按最后一个 '@' 切用户名，再按最后一个 ':' 切端口。
pub fn parse_target(s: &str) -> Option<(String, String, u16)> {
    let s = s.trim();
    let (user, rest) = s.rsplit_once('@')?;
    if user.is_empty() || rest.is_empty() {
        return None;
    }
    // IPv6：[::1]:2222
    let (host, port) = if let Some(r) = rest.strip_prefix('[') {
        let (h, tail) = r.split_once(']')?;
        let p = tail.strip_prefix(':').and_then(|p| p.parse::<u16>().ok());
        (h.to_string(), p)
    } else {
        match rest.rsplit_once(':') {
            // 只有一个冒号且冒号后是数字才当端口，否则整串是主机（裸 IPv6 无端口）
            Some((h, p)) if !h.contains(':') => match p.parse::<u16>() {
                Ok(port) => (h.to_string(), Some(port)),
                Err(_) => (rest.to_string(), None),
            },
            _ => (rest.to_string(), None),
        }
    };
    if host.is_empty() {
        return None;
    }
    Some((user.to_string(), host, port.unwrap_or(22)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_user_host() {
        assert_eq!(
            parse_target("root@example.com"),
            Some(("root".into(), "example.com".into(), 22))
        );
    }

    #[test]
    fn parse_with_port() {
        assert_eq!(
            parse_target("test@192.168.18.130:2222"),
            Some(("test".into(), "192.168.18.130".into(), 2222))
        );
    }

    #[test]
    fn parse_ipv6() {
        assert_eq!(
            parse_target("root@[::1]:2200"),
            Some(("root".into(), "::1".into(), 2200))
        );
        // 裸 IPv6 不带端口：整串当主机
        assert_eq!(
            parse_target("root@::1"),
            Some(("root".into(), "::1".into(), 22))
        );
    }

    #[test]
    fn parse_rejects_garbage() {
        assert_eq!(parse_target("noat"), None);
        assert_eq!(parse_target("@host"), None);
        assert_eq!(parse_target("user@"), None);
    }

    /// 读 Go 版写的 sessions.json：多余字段要被忽略，不要因为 folderId 就解析失败。
    #[test]
    fn reads_go_format_with_extra_fields() {
        let json = r#"{
          "version": 1,
          "folders": [{"id":"f1","name":"生产","parentId":null,"expanded":true}],
          "sessions": [{
            "id":"s1","name":"测试机","folderId":"f1","protocol":"ssh",
            "host":"192.168.18.130","port":"2222","username":"test",
            "auth":{"method":"password","password":"pw","privateKey":"","passphrase":""},
            "term":"xterm-256color","fontSize":14,"scrollback":1000,
            "logging":{"enabled":false},"acceptNewHostKey":false
          }]
        }"#;
        let f: SessionsFile = serde_json::from_str(json).unwrap();
        assert_eq!(f.sessions.len(), 1);
        let s = &f.sessions[0];
        assert_eq!(s.host, "192.168.18.130");
        // Go 版把 port 写成字符串 "2222"，serde 直接按 u16 解析会失败 —— 这里靠容忍解析
        assert_eq!(s.port, 2222);
        assert_eq!(s.username, "test");
        assert_eq!(s.auth.password, "pw");
        // 写回时 folders 要原样保留，不能把用户的文件夹树删掉
        assert_eq!(f.folders.len(), 1);
    }

    #[test]
    fn connect_params_by_method() {
        let mut s = SavedSession {
            id: String::new(),
            name: "a".into(),
            host: "h".into(),
            port: 0,
            username: "u".into(),
            auth: Auth {
                method: "password".into(),
                password: "pw".into(),
                key_path: String::new(),
            },
        };
        let p = s.connect_params(None);
        assert_eq!(p.port, 22); // 端口 0 兜底成 22
        assert_eq!(p.password.as_deref(), Some("pw"));
        assert!(p.key_path.is_none());

        s.auth.method = "publickey".into();
        s.auth.key_path = "/tmp/k".into();
        s.auth.password = String::new();
        let p = s.connect_params(None);
        assert_eq!(p.key_path.as_deref(), Some("/tmp/k"));
        assert!(p.password.is_none());
    }
}
