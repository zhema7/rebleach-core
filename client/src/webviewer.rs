//! Web 只读查看端（RBF1 over 信令 WS）的被控端推流器。
//!
//! 服务端契约见 `docs/Phase2-WebViewer-协议.md`：
//! - 服务端收到 `mode:"view"`/`"record"` 票据的连接后，向被控端发 `Incoming{viewer:true}`；
//! - 被控端**不建 WebRTC、不等 SDP**，直接在既有 WS 上发 `RBF1` 二进制媒体帧（§6）
//!   和 `viewer_payload` 文本帧（§5）；
//! - 收到 `viewer_control` 时按白名单处理（ping/media_feedback/request_keyframe），
//!   `viewer_left` 后最后一个 viewer 断开即停止采集。
//!
//! 编码流**不与 WebRTC 主控端同时存在**：两者各起一套采集/编码线程 + 自愈看门狗，
//! 并会互相重置 `USER_MAX_WIDTH`（采集监督器启动时写默认档），所以信令层做了互斥：
//! - 已有主控端会话时，viewer 接入被明确拒绝（`ControlMsg::Log{level:"error"}`）；
//! - 主控端接入时暂停 RBF1 推流，最后一个主控端断开后自动恢复。
//! 见 `session::viewer_pipeline_allowed` / `should_resume_web_push`。
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::protocol::{ControlMsg, WsMsg};
use crate::rbf1::{self, DEFAULT_MAX_FRAME, KIND_VIDEO};
use crate::video;


/// 进程启动以来的毫秒数（RBF1 的 `ts_ms` 用，单调时钟）
fn now_ms() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// 统计（与 WebRTC 链路同构，供 `viewer_payload` 的 stats 与 AIMD 使用）
pub struct ViewerPush {
    pub stats: Arc<video::Stats>,
    task: tokio::task::JoinHandle<()>,
    frames_dropped: Arc<AtomicU64>,
    /// 通知音频采集线程退出（采集句柄活在该线程里）
    audio_stop: Arc<AtomicBool>,
}

impl ViewerPush {
    /// 丢弃的帧数（链路拥塞 / WS 写队列满）
    pub fn frames_dropped(&self) -> u64 {
        self.frames_dropped.load(Ordering::Relaxed)
    }

    /// 最后一个 viewer 离开时调用：停止采集与推流
    pub fn stop(self) {
        self.shutdown();
    }

    fn shutdown(&self) {
        self.audio_stop.store(true, Ordering::Relaxed);
        self.task.abort();
    }
}

impl Drop for ViewerPush {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// 启动一路 RBF1 推流（每个被控端进程最多一路，多 viewer 共享同一编码流）。
///
/// `ws_tx`：写线程的二进制帧队列（`Vec<u8>` = 一条完整 RBF1 WS 帧）；
/// `ctl_tx`：文本出站通道，用于每秒一次的 `stats`；
/// 返回的 [`ViewerPush`] 需要一直持有，drop 即停。
pub fn spawn(
    ws_tx: mpsc::Sender<Vec<u8>>,
    ctl_tx: mpsc::UnboundedSender<WsMsg>,
    fps: u64,
) -> ViewerPush {
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(video::SEND_QUEUE_CAP);
    let stats = Arc::new(video::Stats::new(video::DEFAULT_BITRATE));
    let cap = video::spawn_capture_supervisor(tx, fps, stats.clone());

    // RBF1 音频（契约 §6）：48kHz 双声道 s16le，20ms 一帧，seq 与视频独立。
    // 打开 WASAPI/cpal 最坏要等 3s（音频服务未响应/设备被独占），**不能**放在信令循环里同步做，
    // 否则心跳、Offer 处理、viewer 控制都会一起卡住。这里交给独立线程，句柄留在该线程保活。
    let (pcm_tx, mut pcm_rx) = mpsc::channel::<Vec<u8>>(16);
    // 保活一个发送端：音频线程退出后 recv 不会立刻返回 None（否则会误伤视频推流）
    let pcm_hold = pcm_tx.clone();
    let audio_stop = Arc::new(AtomicBool::new(false));
    let audio_stop_thread = audio_stop.clone();
    let ctl_notice = ctl_tx.clone();
    if let Err(e) = std::thread::Builder::new()
        .name("rbf1-audio".into())
        .spawn(move || {
            let requested = crate::audio::source_from_env();
            match crate::audio::start_capture_with(
                crate::audio::AudioSink::Pcm48Stereo(pcm_tx),
                crate::audio_codec::Codec::Pcm48Stereo,
                requested,
            ) {
                Ok(h) => {
                    info!(
                        "🎧 RBF1 音频已启用（48kHz 2ch s16le，源={}）",
                        h.source.name()
                    );
                    if h.source != requested {
                        // 通知页面：实际源与请求不一致（不是静默降级）
                        let _ = ctl_notice.send(WsMsg::ViewerPayload {
                            viewer: String::new(),
                            payload: ControlMsg::Log {
                                level: "warn".into(),
                                msg: format!(
                                    "系统声音不可用，已回退{}；如需系统声音请检查被控端音频输出设备",
                                    h.source.name()
                                ),
                            }
                            .to_json(),
                        });
                    }
                    // 采集句柄必须活到停止：drop 即 Stream::pause → 采集停止
                    while !audio_stop_thread.load(Ordering::Relaxed) {
                        std::thread::sleep(std::time::Duration::from_millis(200));
                    }
                    drop(h);
                    info!("🔇 RBF1 音频采集已停止");
                }
                Err(e) => {
                    warn!("RBF1 音频不可用，仅推视频: {e:#}");
                    let _ = ctl_notice.send(WsMsg::ViewerPayload {
                        viewer: String::new(),
                        payload: ControlMsg::Log {
                            level: "warn".into(),
                            msg: format!("音频不可用（仅视频）：{e:#}"),
                        }
                        .to_json(),
                    });
                }
            }
        })
    {
        warn!("RBF1 音频线程创建失败（仅推视频）: {e}");
    }
    let dropped = Arc::new(AtomicU64::new(0));
    let dropped_task = dropped.clone();
    let stats_task = stats.clone();

    let task = tokio::spawn(async move {
        // 句柄必须活到任务结束，否则采集线程会被回收
        let _cap = cap;
        let _pcm_hold = pcm_hold;
        let mut audio_seq: u32 = 0;
        let mut seq: u32 = 0;
        let mut sent: u64 = 0;
        let mut last = Instant::now();
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    // Web viewer 的 feedback 与 WebRTC 主控端共用同一套 AIMD：
                    // RBF1 走可靠有序的 WS，没有 DC 排队，所以 buffered 恒为 0。
                    let goodput = stats_task.remote_goodput_kbps.load(Ordering::Relaxed) as f32;
                    video::adapt_bitrate(&stats_task, 0, goodput);
                    // §5：agent → viewer 的 stats（viewer 为空 = 广播给该设备所有 viewer）
                    let msg = ControlMsg::Stats {
                        fps: stats_task.fps_target.load(Ordering::Relaxed) as f32,
                        kbps: stats_task.bitrate.load(Ordering::Relaxed) as f32 / 1000.0,
                        buffered: 0,
                    };
                    let _ = ctl_tx.send(WsMsg::ViewerPayload {
                        viewer: String::new(),
                        payload: msg.to_json(),
                    });
                }
                pcm = pcm_rx.recv() => {
                    let Some(pcm) = pcm else { break };
                    // 一帧 20ms（960 样点 × 2 声道 × 2 字节 = 3840 B），远小于 256KiB，单片即发
                    let frags = rbf1::fragment(
                        audio_seq,
                        rbf1::KIND_AUDIO,
                        false,
                        now_ms(),
                        crate::audio_codec::OPUS_SAMPLE_RATE as u16,
                        2,
                        &pcm,
                        DEFAULT_MAX_FRAME,
                    );
                    if ws_tx.capacity() < frags.len() {
                        continue;
                    }
                    let mut ok = true;
                    for f in frags {
                        if ws_tx.try_send(f).is_err() {
                            ok = false;
                            break;
                        }
                    }
                    if ok {
                        audio_seq = audio_seq.wrapping_add(1);
                    }
                }
                got = rx.recv() => {
                    let Some(payload) = got else { break };
                    // 队列里是 `[1B key][Annex-B]`
                    let Some((key, au)) = crate::session::split_key_prefix(payload) else {
                        continue;
                    };
                    let (w, h) = rbf1::au_dimensions(&au);
                    let frags = rbf1::fragment(
                        seq,
                        KIND_VIDEO,
                        key,
                        now_ms(),
                        w,
                        h,
                        &au,
                        DEFAULT_MAX_FRAME,
                    );
                    // 整帧要么全发要么不发：只发一半会让 viewer 解出坏帧
                    if ws_tx.capacity() < frags.len() {
                        dropped_task.fetch_add(1, Ordering::Relaxed);
                        debug!("RBF1 推流队列满（{} 片），丢弃该帧", frags.len());
                        continue;
                    }
                    let mut ok = true;
                    for f in frags {
                        if ws_tx.try_send(f).is_err() {
                            ok = false;
                            break;
                        }
                    }
                    if !ok {
                        dropped_task.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    seq = seq.wrapping_add(1);
                    sent += 1;
                    last = Instant::now();
                }
            }
        }
        info!(
            "🛑 RBF1 推流结束：已发 {sent} 帧，丢 {} 帧，最后一帧 {:.1}s 前",
            dropped_task.load(Ordering::Relaxed),
            last.elapsed().as_secs_f32()
        );
    });

    info!("🌐 已启动 Web 查看端推流（RBF1，fps={fps}）");
    ViewerPush {
        stats,
        task,
        frames_dropped: dropped,
        audio_stop,
    }
}

/// 处理 viewer 发来的控制消息（服务端已做白名单，这里再兜一层）。
///
/// 返回需要回给该 viewer 的文本消息（`pong` 等）。
pub fn handle_control(stats: &video::Stats, payload: &str) -> Option<ControlMsg> {
    let m: ControlMsg = serde_json::from_str(payload).ok()?;
    if !crate::protocol::viewer_allows(&m) {
        debug!("RBF1 viewer 发来非白名单消息，已忽略");
        return None;
    }
    match m {
        ControlMsg::Ping { t_ms } => Some(ControlMsg::Pong { t_ms }),
        ControlMsg::RequestKeyframe => {
            stats.keyframe_req.fetch_add(1, Ordering::Relaxed);
            info!("🖼️ Web viewer 请求关键帧");
            None
        }
        ControlMsg::MediaFeedback {
            recv_fps,
            lost_frames,
            goodput_kbps,
            jitter_ms,
            rtt_ms,
        } => {
            stats
                .remote_fps_x10
                .store((recv_fps * 10.0) as u32, Ordering::Relaxed);
            stats
                .remote_goodput_kbps
                .store(goodput_kbps as u32, Ordering::Relaxed);
            stats.remote_rtt_ms.store(rtt_ms as u32, Ordering::Relaxed);
            // lost_frames 是窗口内绝对数，折算成千分比
            let total = recv_fps.max(0.0) + lost_frames as f32;
            let permille = if total > 0.0 {
                (lost_frames as f32 * 1000.0 / total) as u32
            } else {
                0
            };
            stats
                .remote_loss_permille
                .store(permille, Ordering::Relaxed);
            debug!(
                "RBF1 feedback: {recv_fps:.1}fps, 丢 {lost_frames}, jitter {jitter_ms:.1}ms, rtt {rtt_ms:.1}ms"
            );
            None
        }
        _ => None,
    }
}
