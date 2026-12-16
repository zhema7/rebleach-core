//! DataChannel 有序写队列。
//!
//! 背景：term / tunnel 通道此前对每条消息 `rt.spawn` 一个发送任务，
//! 既无法保证发送顺序（隧道是原始 TCP 字节流，乱序即协议破坏；
//! 终端输出乱序即花屏/串行），又会在高吞吐时产生大量短命任务。
//!
//! 这里改成"每通道一个写任务 + 有界队列"：
//! - `send()`：同步投递，队列满时丢弃并限流告警（适用于可容忍丢包的终端输出）；
//! - `send_await()`：异步投递，队列满时等待（适用于不能丢字节的隧道 TCP 流）。
//!
//! 队列有界即内存有界；写任务串行 `dc.send().await`，顺序与投递顺序一致。

use std::sync::Arc;

use bytes::Bytes;
use tokio::sync::mpsc;
use tracing::warn;
use webrtc::data_channel::RTCDataChannel;

/// 一条 DataChannel 的单写者句柄。
pub struct DcWriter {
    tx: mpsc::Sender<Bytes>,
}

impl DcWriter {
    /// 在当前 tokio 运行时上启动写任务。无运行时时返回 None（调用方退化为丢弃）。
    pub fn spawn(dc: Arc<RTCDataChannel>, capacity: usize) -> Option<Self> {
        let rt = tokio::runtime::Handle::try_current().ok()?;
        let (tx, mut rx) = mpsc::channel::<Bytes>(capacity.max(1));
        rt.spawn(async move {
            while let Some(bytes) = rx.recv().await {
                if dc.send(&bytes).await.is_err() {
                    // 通道已关闭：退出写任务，后续 send 会拿到 Closed
                    break;
                }
            }
        });
        Some(Self { tx })
    }

    /// 同步投递（队列满则丢弃本帧）。返回是否已入队。
    pub fn send(&self, bytes: Bytes) -> bool {
        match self.tx.try_send(bytes) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => {
                warn!("📤 发送队列已满，丢弃一帧（接收端处理不过来）");
                false
            }
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        }
    }

    /// 异步投递：队列满时等待，保证不丢字节（顺序仍由队列保证）。
    pub async fn send_await(&self, bytes: Bytes) -> bool {
        self.tx.send(bytes).await.is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_preserves_order_and_reports_closed() {
        let (tx, mut rx) = mpsc::channel::<Bytes>(4);
        for i in 0..4u8 {
            assert!(tx.try_send(Bytes::from(vec![i])).is_ok());
        }
        // 队列满：try_send 失败（对应 DcWriter::send 的丢弃分支）
        assert!(tx.try_send(Bytes::from(vec![9u8])).is_err());
        for i in 0..4u8 {
            let got = rx.try_recv().expect("队列应按投递顺序取出");
            assert_eq!(got.to_vec(), vec![i]);
        }
        drop(rx);
        assert!(tx.is_closed());
    }
}
