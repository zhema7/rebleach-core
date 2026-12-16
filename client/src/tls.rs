//! 信令连接 TLS：可配置的信任模型。
//!
//! 历史问题：这里无条件只信任编译期内置的自签 CA（`certs/rebleach-root.crt`），
//! 导致"用公网证书（Let's Encrypt / Caddy 自动 HTTPS）部署的服务端连不上"，
//! 也无法适配企业自建 CA。
//!
//! 现在支持三种模式，由环境变量 `RBLEACH_TLS_MODE` 选择：
//!
//! | 模式 | 行为 | 适用 |
//! |---|---|---|
//! | `auto`（默认） | 先按**公共 CA**（tokio-tungstenite 内置 webpki-roots）连接；若证书不被公共 CA 信任，自动回退到**固定 CA** 再连一次 | 混合部署：公私网证书都能用 |
//! | `system` | 只按公共 CA 校验 | 公网证书部署（推荐正式环境） |
//! | `pinned` | 只按固定 CA 校验 | 私有部署 / 离线环境 / 需要 pin 的场景 |
//!
//! 固定 CA 的来源优先级：`RBLEACH_CA_FILE`（PEM，可放多张证书）> 编译内置 CA。
//! 因此私有部署既可以继续用内置 CA，也可以指向自建 CA 文件，无需重新编译。
//!
//! 注意：`auto` 的"先公共后固定"意味着私有 CA 部署会多一次失败的 TLS 握手
//! （约 1 个 RTT）。在意建连时延的私有部署请显式设置 `RBLEACH_TLS_MODE=pinned`。

use std::io::Cursor;
use std::sync::Arc;

use anyhow::{Context, Result};
use tokio_tungstenite::Connector;

const BUNDLED_CA_PEM: &[u8] = include_bytes!("../certs/rebleach-root.crt");

/// 信令 WebSocket 流类型（供 `connect_signaling` 的返回类型使用）
pub type SignalingWs = tokio_tungstenite::WebSocketStream<
    tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
>;
/// 信令握手响应类型
pub type SignalingResp = tokio_tungstenite::tungstenite::handshake::client::Response;

/// 信任模式
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustMode {
    /// 先公共 CA，失败再回退固定 CA
    Auto,
    /// 只用公共 CA（webpki-roots）
    System,
    /// 只用固定 CA（内置或 `RBLEACH_CA_FILE`）
    Pinned,
}

/// 读取 `RBLEACH_TLS_MODE`（大小写不敏感，未知值按 `auto` 处理）
pub fn mode() -> TrustMode {
    match std::env::var("RBLEACH_TLS_MODE")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "system" | "public" | "webpki" => TrustMode::System,
        "pinned" | "private" | "ca" => TrustMode::Pinned,
        _ => TrustMode::Auto,
    }
}

/// 固定 CA 的 PEM 字节：`RBLEACH_CA_FILE` 优先，否则用编译内置 CA
fn ca_pem() -> Option<Vec<u8>> {
    if let Ok(p) = std::env::var("RBLEACH_CA_FILE") {
        let p = p.trim();
        if !p.is_empty() {
            match std::fs::read(p) {
                Ok(b) => return Some(b),
                Err(e) => {
                    tracing::warn!("读取 RBLEACH_CA_FILE={p} 失败（回退内置 CA）: {e}");
                }
            }
        }
    }
    Some(BUNDLED_CA_PEM.to_vec())
}

/// 固定 CA 的 rustls 配置（进程内缓存：复用同一份配置可保留 TLS 会话票据，
/// 重连时能走缩写握手；旧实现每次连接都新建 ClientConfig，永远不会恢复会话）。
fn pinned_config() -> Option<Arc<rustls::ClientConfig>> {
    static CFG: std::sync::OnceLock<Option<Arc<rustls::ClientConfig>>> =
        std::sync::OnceLock::new();
    CFG.get_or_init(|| {
        let pem = ca_pem()?;
        let mut roots = rustls::RootCertStore::empty();
        let mut added = 0usize;
        for cert in rustls_pemfile::certs(&mut Cursor::new(pem)).flatten() {
            if roots.add(cert).is_ok() {
                added += 1;
            }
        }
        if added == 0 {
            tracing::error!("固定 CA 中没有任何可用证书");
            return None;
        }
        let cfg = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        Some(Arc::new(cfg))
    })
    .clone()
}

/// 固定 CA 的 connector（内置 CA 或 `RBLEACH_CA_FILE`）
pub fn pinned_connector() -> Option<Connector> {
    pinned_config().map(Connector::Rustls)
}

/// 错误文本是否指向"证书不被信任"（用于 auto 模式回退判断）
fn cert_error_hint(text: &str) -> bool {
    let s = text.to_ascii_lowercase();
    s.contains("certificate")
        || s.contains("unknownissuer")
        || s.contains("unknown issuer")
        || s.contains("bad signature")
        || s.contains("invalid peer")
}

fn is_cert_error(e: &tokio_tungstenite::tungstenite::Error) -> bool {
    cert_error_hint(&e.to_string())
}

/// 建立信令 WebSocket（含 TLS 信任策略）。
///
/// 这是 session / headless 唯一的建连入口：把"信任模式选择 + 回退"收敛在这里，
/// 避免两处各写一遍导致策略漂移。
pub async fn connect_signaling(url: &str) -> Result<(SignalingWs, SignalingResp)> {
    match mode() {
        TrustMode::System => {
            tokio_tungstenite::connect_async_tls_with_config(url, None, false, None)
                .await
                .context("wss 连接失败（公共 CA 信任）")
        }
        TrustMode::Pinned => {
            let connector = pinned_connector()
                .context("RBLEACH_TLS_MODE=pinned 但没有可用的固定 CA（检查 RBLEACH_CA_FILE）")?;
            tokio_tungstenite::connect_async_tls_with_config(url, None, false, Some(connector))
                .await
                .context("wss 连接失败（固定 CA 信任）")
        }
        TrustMode::Auto => {
            match tokio_tungstenite::connect_async_tls_with_config(url, None, false, None).await {
                Ok(v) => Ok(v),
                Err(e) if is_cert_error(&e) => {
                    let Some(connector) = pinned_connector() else {
                        return Err(anyhow::Error::new(e)
                            .context("wss 证书不被公共 CA 信任，且没有可用的固定 CA"));
                    };
                    tracing::info!("🔐 公共 CA 校验未通过，回退到固定 CA 重连: {e}");
                    tokio_tungstenite::connect_async_tls_with_config(
                        url,
                        None,
                        false,
                        Some(connector),
                    )
                    .await
                    .context("wss 连接失败（回退固定 CA 后仍失败）")
                }
                Err(e) => Err(anyhow::Error::new(e).context("wss 连接失败（公共 CA 信任）")),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_ca_is_parseable() {
        // 内置 CA 是私有部署的最后兜底：文件缺失/损坏必须在测试阶段暴露
        assert!(
            pinned_connector().is_some(),
            "内置 CA（client/certs/rebleach-root.crt）应能解析出至少一张证书"
        );
    }

    #[test]
    fn cert_error_hint_matches_rustls_messages() {
        assert!(cert_error_hint("invalid peer certificate: UnknownIssuer"));
        assert!(cert_error_hint("received fatal alert: BadCertificate"));
        assert!(!cert_error_hint("Connection refused (os error 111)"));
        assert!(!cert_error_hint("unexpected EOF"));
    }

    #[test]
    fn trust_mode_default_is_auto() {
        // 不修改进程环境（edition 2024 下 set_var 是 unsafe，且会污染并行测试），
        // 仅验证未设置时落到 Auto 的映射逻辑。
        let raw = std::env::var("RBLEACH_TLS_MODE").unwrap_or_default();
        if raw.trim().is_empty() {
            assert_eq!(mode(), TrustMode::Auto);
        }
    }
}
