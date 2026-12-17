//! 录制端落盘：H.264 直封 MP4（不转码）+ 音频按线上格式写入 + 分段 + 审计。
//!
//! 设计约束（见 Phase 2 录制契约）：
//! - **不转码**：H.264 Annex-B 只做 NAL 重打包（Annex-B → AVCC 4 字节长度前缀），
//!   参数集（SPS/PPS）同时写进 `avcC` 与码流内，播放器/ffmpeg 都能直接解；
//! - **音频独立成文件**：MP4 **只含视频轨**（不把音频塞进 MP4，避免 Opus-in-MP4 的
//!   播放器兼容问题与 AAC 转码/专利问题）。RBF1 的 s16le PCM（48k/2ch）在启用 `opus`
//!   feature 时现场编码成 Ogg Opus，否则原样写 WAV；旧 DataChannel 的 AFOP Opus 包
//!   直接封装成 Ogg；
//! - **不阻塞会话**：写盘在独立线程，帧经有界通道投递；通道满即丢帧并计数，
//!   磁盘抖动绝不会反压 DataChannel；
//! - **可单测**：容器写入全部是纯结构，Linux 上 `cargo test --no-default-features` 可跑。
//!
//! 分段：默认按 300s 或 2GiB 切分（可用 `RecordConfig` 覆盖）；每段必须以关键帧开头，
//! 参数集变化（分辨率/档位切换）也会触发换段；断线重连后从下一个关键帧续录新段。
use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use tracing::{info, warn};

// ============================================================
// 配置 / 统计 / 消息
// ============================================================
/// 录制参数
#[derive(Debug, Clone)]
pub struct RecordConfig {
    /// 输出目录（不存在会自动创建；审计日志也写在这里）
    pub out_dir: PathBuf,
    /// 单段最长时长（秒），0 = 不按时间切
    pub segment_secs: u64,
    /// 单段最大字节数，0 = 用内部上限 2GiB（保证 MP4 的 32 位偏移不溢出）
    pub segment_bytes: u64,
    /// 帧队列深度：满了就丢帧（宁可掉帧也不阻塞 DataChannel）
    pub queue_depth: usize,
}

impl Default for RecordConfig {
    fn default() -> Self {
        Self {
            out_dir: PathBuf::from("recordings"),
            segment_secs: 300,
            segment_bytes: 0,
            queue_depth: 8,
        }
    }
}

/// 录制统计（多线程共享，供日志与审计汇总）
#[derive(Debug, Default)]
pub struct RecordStats {
    /// 收到的视频帧
    pub frames_in: AtomicU64,
    /// 因队列满/等关键帧而丢弃的帧
    pub frames_dropped: AtomicU64,
    /// 实际写进 MP4 的帧
    pub frames_written: AtomicU64,
    /// 写入的音频包
    pub audio_packets: AtomicU64,
    /// 累计写入字节（视频 + 音频）
    pub bytes_written: AtomicU64,
    /// 已完成的段数
    pub segments: AtomicU64,
    /// 写盘错误次数（不影响主会话，只影响录制）
    pub errors: AtomicU64,
}

/// 录制线程消息
pub enum RecordMsg {
    /// 一帧 H.264（Annex-B，不含 `[1B key]` 前缀）
    Video {
        key: bool,
        ts_ms: u32,
        data: Vec<u8>,
    },
    /// 音频帧。`rate`/`channels` 来自 RBF1 帧头；
    /// 旧 DataChannel 路径传 0/0（AFOP Opus 包或 16k mono 裸 PCM，由落盘端自行判断）。
    Audio {
        data: Vec<u8>,
        rate: u16,
        channels: u16,
    },
    /// 会话断开：收尾当前分段，等下一个关键帧开新段
    SessionEnd,
    /// 审计事件（写 audit.jsonl）
    Audit {
        event: &'static str,
        detail: String,
    },
    /// 退出：收尾所有文件
    Shutdown,
}

// ============================================================
// 对外句柄
// ============================================================
/// 录制器句柄：所有投递都是 `try_send`，绝不阻塞调用方（网络回调/异步任务）。
pub struct Recorder {
    tx: SyncSender<RecordMsg>,
    join: parking_lot::Mutex<Option<std::thread::JoinHandle<()>>>,
    stats: Arc<RecordStats>,
}

impl Recorder {
    /// 启动录制线程（失败只影响录制，不影响主会话）
    pub fn start(cfg: RecordConfig) -> Result<Self> {
        std::fs::create_dir_all(&cfg.out_dir)
            .with_context(|| format!("创建录制目录失败: {}", cfg.out_dir.display()))?;
        let depth = cfg.queue_depth.max(2);
        let (tx, rx) = sync_channel::<RecordMsg>(depth);
        let stats: Arc<RecordStats> = Arc::default();
        let st = stats.clone();
        let join = std::thread::Builder::new()
            .name("rebleach-recorder".into())
            .spawn(move || writer_thread(cfg, rx, st))
            .context("启动录制线程失败")?;
        info!("⏺️ 录制线程已启动");
        Ok(Self {
            tx,
            join: parking_lot::Mutex::new(Some(join)),
            stats,
        })
    }

    pub fn stats(&self) -> Arc<RecordStats> {
        self.stats.clone()
    }

    /// 投递一帧（满则丢帧并计数）
    pub fn video(&self, key: bool, ts_ms: u32, data: Vec<u8>) {
        match self.tx.try_send(RecordMsg::Video { key, ts_ms, data }) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                self.stats.frames_dropped.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Disconnected(_)) => {
                // 写盘线程已退出（磁盘错误等）：静默丢帧，主会话继续
            }
        }
    }

    /// 旧 DataChannel 音频包（AFOP Opus 或 16k mono 裸 PCM）
    pub fn audio(&self, data: Vec<u8>) {
        let _ = self.tx.try_send(RecordMsg::Audio {
            data,
            rate: 0,
            channels: 0,
        });
    }

    /// RBF1 音频帧：s16le 交织 PCM，格式来自帧头（Web 查看端固定 48k/2ch）
    pub fn audio_pcm(&self, rate: u16, channels: u16, data: Vec<u8>) {
        let _ = self.tx.try_send(RecordMsg::Audio {
            data,
            rate,
            channels,
        });
    }

    /// 会话断开（断线重连前调用：当前段正常收尾）
    pub fn session_end(&self) {
        let _ = self.tx.try_send(RecordMsg::SessionEnd);
    }

    /// 写一条审计事件
    pub fn audit(&self, event: &'static str, detail: impl Into<String>) {
        let _ = self.tx.try_send(RecordMsg::Audit {
            event,
            detail: detail.into(),
        });
    }

    /// 收尾并等待写盘线程退出（幂等；句柄可被 `Arc` 共享，故取 `&self`）
    pub fn finish(&self) -> Arc<RecordStats> {
        // Shutdown 可能因队列满而投递失败：直接丢弃 tx 也能让线程 recv 返回 Err 退出
        let _ = self.tx.send(RecordMsg::Shutdown);
        if let Some(h) = self.join.lock().take() {
            let _ = h.join();
        }
        self.stats.clone()
    }
}

// ============================================================
// 写盘线程
// ============================================================
fn writer_thread(cfg: RecordConfig, rx: Receiver<RecordMsg>, stats: Arc<RecordStats>) {
    let mut audit = match AuditLog::open(&cfg.out_dir) {
        Ok(a) => Some(a),
        Err(e) => {
            warn!("审计日志打开失败（录制继续）: {e:#}");
            None
        }
    };
    if let Some(a) = audit.as_mut() {
        a.write("recorder_start", &cfg.out_dir.display().to_string());
    }
    let mut state = RecorderState::new(cfg);
    loop {
        match rx.recv() {
            Ok(RecordMsg::Video { key, ts_ms, data }) => {
                stats.frames_in.fetch_add(1, Ordering::Relaxed);
                match state.on_video(key, ts_ms, &data, &stats, audit.as_mut()) {
                    Ok(true) => {}
                    Ok(false) => {
                        stats.frames_dropped.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(e) => {
                        stats.errors.fetch_add(1, Ordering::Relaxed);
                        warn!("⚠️ 录制写盘失败: {e:#}");
                        if let Some(a) = audit.as_mut() {
                            a.write("writer_error", &format!("{e:#}"));
                        }
                    }
                }
            }
            Ok(RecordMsg::Audio {
                data,
                rate,
                channels,
            }) => {
                if let Err(e) = state.on_audio(&data, rate, channels, &stats) {
                    stats.errors.fetch_add(1, Ordering::Relaxed);
                    warn!("⚠️ 音频写盘失败: {e:#}");
                }
            }
            Ok(RecordMsg::SessionEnd) => {
                if let Some(a) = audit.as_mut() {
                    a.write("session_lost", "");
                }
                state.close_segment("disconnect", &stats, audit.as_mut());
            }
            Ok(RecordMsg::Audit { event, detail }) => {
                if let Some(a) = audit.as_mut() {
                    a.write(event, &detail);
                }
            }
            Ok(RecordMsg::Shutdown) | Err(_) => break,
        }
    }
    state.close_segment("shutdown", &stats, audit.as_mut());
    if let Some(a) = audit.as_mut() {
        a.write(
            "recorder_stop",
            &format!(
                "frames_in={} written={} dropped={} audio={} bytes={} segments={}",
                stats.frames_in.load(Ordering::Relaxed),
                stats.frames_written.load(Ordering::Relaxed),
                stats.frames_dropped.load(Ordering::Relaxed),
                stats.audio_packets.load(Ordering::Relaxed),
                stats.bytes_written.load(Ordering::Relaxed),
                stats.segments.load(Ordering::Relaxed),
            ),
        );
    }
    info!("⏹️ 录制线程退出");
}

/// 录制状态机：段管理 + 关键帧门控 + 音频格式选择
struct RecorderState {
    cfg: RecordConfig,
    video: Option<Mp4Writer>,
    audio: Option<AudioSink>,
    stem: Option<String>,
    seg_index: u64,
    seg_started: Option<Instant>,
}

impl RecorderState {
    fn new(cfg: RecordConfig) -> Self {
        Self {
            cfg,
            video: None,
            audio: None,
            stem: None,
            seg_index: 0,
            seg_started: None,
        }
    }

    fn on_video(
        &mut self,
        key: bool,
        ts_ms: u32,
        data: &[u8],
        stats: &RecordStats,
        mut audit: Option<&mut AuditLog>,
    ) -> Result<bool> {
        if self.video.is_none() {
            if !key {
                return Ok(false); // 等关键帧，避免开头无法解码
            }
            self.open_segment(audit.as_deref_mut())?;
        }
        // 参数集变化（分辨率/画质档位切换）：先收尾旧段，再用当前关键帧开新段，
        // 保证每段的 avcC 与码流一致。
        if self
            .video
            .as_ref()
            .is_some_and(|w| w.params_changed_by(data))
        {
            self.close_segment("param-change", stats, audit.as_deref_mut());
            if !key {
                return Ok(false); // 等下一个关键帧再开新段
            }
            self.open_segment(audit.as_deref_mut())?;
        }
        let wrote = {
            let Some(w) = self.video.as_mut() else {
                return Ok(false);
            };
            w.push_au(data, key, ts_ms)?
        };
        if !wrote {
            return Ok(false); // 只有参数集、没有片数据
        }
        stats.frames_written.fetch_add(1, Ordering::Relaxed);
        let expired = self
            .video
            .as_ref()
            .is_some_and(|w| self.segment_expired(w));
        if expired {
            self.close_segment("segment-limit", stats, audit);
        }
        Ok(true)
    }

    fn on_audio(
        &mut self,
        data: &[u8],
        rate: u16,
        channels: u16,
        stats: &RecordStats,
    ) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        if self.audio.is_none() {
            // 纯音频（对端未开视频）也要能录：先分配段名
            if self.stem.is_none() {
                self.begin_stem();
            }
            let stem = self.stem.clone().unwrap_or_else(|| "rec".into());
            self.audio = Some(AudioSink::open(
                &self.cfg.out_dir,
                &stem,
                data,
                if rate > 0 {
                    Some((rate as u32, channels))
                } else {
                    None
                },
            )?);
        }
        if let Some(a) = self.audio.as_mut() {
            let before = a.bytes();
            a.push(data, rate, channels)?;
            let delta = a.bytes().saturating_sub(before);
            stats.audio_packets.fetch_add(1, Ordering::Relaxed);
            stats.bytes_written.fetch_add(delta, Ordering::Relaxed);
        }
        Ok(())
    }

    /// 分配段名：`rec-20261217-111322-000`
    fn begin_stem(&mut self) -> String {
        let stem = format!("rec-{}-{:03}", timestamp_tag(), self.seg_index);
        self.seg_index += 1;
        self.stem = Some(stem.clone());
        self.seg_started = Some(Instant::now());
        stem
    }

    fn open_segment(&mut self, audit: Option<&mut AuditLog>) -> Result<()> {
        let stem = match self.stem.clone() {
            Some(s) => s,
            None => self.begin_stem(),
        };
        let path = self.cfg.out_dir.join(format!("{stem}.mp4"));
        let w = Mp4Writer::create(&path)?;
        info!("⏺️ 开始录制分段 {}", path.display());
        let mut a = audit;
        if let Some(log) = a.as_deref_mut() {
            log.write("segment_open", &path.display().to_string());
        }
        self.video = Some(w);
        Ok(())
    }

    fn segment_expired(&self, w: &Mp4Writer) -> bool {
        if self.cfg.segment_secs > 0
            && self
                .seg_started
                .is_some_and(|t| t.elapsed() >= Duration::from_secs(self.cfg.segment_secs))
        {
            return true;
        }
        let cap = if self.cfg.segment_bytes == 0 {
            2 * 1024 * 1024 * 1024
        } else {
            self.cfg.segment_bytes
        };
        w.bytes_written() >= cap
    }

    /// 收尾当前段（幂等）
    fn close_segment(
        &mut self,
        reason: &str,
        stats: &RecordStats,
        mut audit: Option<&mut AuditLog>,
    ) {
        if let Some(mut w) = self.video.take() {
            let path = w.path.clone();
            let bytes = w.bytes_written();
            match w.finish() {
                Ok(true) => {
                    stats.segments.fetch_add(1, Ordering::Relaxed);
                    stats.bytes_written.fetch_add(bytes, Ordering::Relaxed);
                    info!("⏹️ 分段结束 {}（{reason}，{} 字节）", path.display(), bytes);
                    if let Some(log) = audit.as_deref_mut() {
                        log.write(
                            "segment_close",
                            &format!("{} reason={reason} bytes={bytes}", path.display()),
                        );
                    }
                }
                Ok(false) => {
                    // 没有可写样本：空文件已由 finish 删除
                }
                Err(e) => {
                    stats.errors.fetch_add(1, Ordering::Relaxed);
                    warn!("⚠️ 分段收尾失败 {}: {e:#}", path.display());
                    if let Some(log) = audit.as_deref_mut() {
                        log.write("writer_error", &format!("close {e:#}"));
                    }
                }
            }
        }
        if let Some(a) = self.audio.take() {
            let bytes = a.bytes();
            match a.finish() {
                Ok(()) => {
                    stats.bytes_written.fetch_add(bytes, Ordering::Relaxed);
                }
                Err(e) => {
                    stats.errors.fetch_add(1, Ordering::Relaxed);
                    warn!("⚠️ 音频收尾失败: {e:#}");
                }
            }
        }
        // 段名作废，下一段重新分配（保证音视频同名同段）
        self.stem = None;
        self.seg_started = None;
    }
}

// ============================================================
// Annex-B 解析
// ============================================================
/// 拆出一个 Annex-B 码流里的 NAL 单元（去掉起始码）
pub fn split_annex_b(data: &[u8]) -> Vec<&[u8]> {
    // (起始码首字节位置, NAL 负载起始位置)
    let mut starts: Vec<(usize, usize)> = Vec::new();
    let mut i = 0usize;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                starts.push((i, i + 3));
                i += 3;
                continue;
            }
            if i + 4 <= data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                starts.push((i, i + 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }
    let mut out = Vec::with_capacity(starts.len());
    for (k, &(_, payload_start)) in starts.iter().enumerate() {
        // 下一段的起始码首字节就是本 NAL 的结束位置（起始码不属于 NAL）
        let end = starts
            .get(k + 1)
            .map(|&(code_start, _)| code_start)
            .unwrap_or(data.len());
        if end > payload_start {
            out.push(&data[payload_start..end]);
        }
    }
    out
}

/// NAL 类型（H.264 头字节低 5 位）
fn nal_type(nal: &[u8]) -> u8 {
    nal.first().map(|b| b & 0x1f).unwrap_or(0)
}

/// 去掉防竞争字节（00 00 03 → 00 00），得到 RBSP
fn to_rbsp(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0usize;
    for &b in nal {
        if zeros >= 2 && b == 0x03 {
            zeros = 0;
            continue;
        }
        if b == 0 {
            zeros += 1;
        } else {
            zeros = 0;
        }
        out.push(b);
    }
    out
}

/// 位读取器（SPS 解析用）
struct BitReader<'a> {
    data: &'a [u8],
    bit: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit: 0 }
    }

    fn u1(&mut self) -> Option<u32> {
        let byte = *self.data.get(self.bit / 8)?;
        let shift = 7 - (self.bit % 8);
        self.bit += 1;
        Some(((byte >> shift) & 1) as u32)
    }

    fn u(&mut self, n: u32) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) | self.u1()?;
        }
        Some(v)
    }

    /// 无符号指数哥伦布
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0u32;
        while self.u1()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        let rest = if zeros == 0 { 0 } else { self.u(zeros)? };
        Some(((1u32 << zeros) - 1).saturating_add(rest))
    }

    /// 有符号指数哥伦布
    fn se(&mut self) -> Option<i32> {
        let v = self.ue()?;
        let half = (v + 1) / 2;
        Some(if v % 2 == 0 {
            -(half as i32)
        } else {
            half as i32
        })
    }
}

/// SPS 关键字段
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpsInfo {
    pub profile: u8,
    pub compat: u8,
    pub level: u8,
    pub width: u32,
    pub height: u32,
}

/// 解析 SPS 得到编码宽高（MP4 的 avc1/tkhd 需要）。
///
/// 只实现 H.264 常见主流语法；遇到 scaling list 等罕见选项返回 None，
/// 调用方回退到发送端帧头里的宽高（或 1920x1080 兜底）。
pub fn parse_sps(nal: &[u8]) -> Option<SpsInfo> {
    if nal.len() < 4 || nal_type(nal) != 7 {
        return None;
    }
    let profile = nal[1];
    let compat = nal[2];
    let level = nal[3];
    // 跳过 1 字节 NAL 头再取 RBSP（头字节里是 nal_ref_idc/nal_unit_type）
    let rbsp = to_rbsp(&nal[1..]);
    let mut br = BitReader::new(&rbsp);
    let _profile = br.u(8)?;
    let _compat = br.u(8)?;
    let _level = br.u(8)?;
    let _sps_id = br.ue()?;
    let mut chroma_format_idc = 1u32;
    if matches!(
        profile,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma_format_idc = br.ue()?;
        if chroma_format_idc == 3 {
            let _separate_colour_plane = br.u1()?;
        }
        let _bit_depth_luma = br.ue()?;
        let _bit_depth_chroma = br.ue()?;
        let _qpprime = br.u1()?;
        let scaling = br.u1()?;
        if scaling == 1 {
            return None; // scaling list 很少见，不解析
        }
    }
    let _log2_max_frame_num = br.ue()?;
    let pic_order_cnt_type = br.ue()?;
    if pic_order_cnt_type == 0 {
        let _log2_max_poc_lsb = br.ue()?;
    } else if pic_order_cnt_type == 1 {
        let _delta_pic_order_always_zero = br.u1()?;
        let _offset_non_ref = br.se()?;
        let _offset_top_bottom = br.se()?;
        let n = br.ue()?;
        for _ in 0..n.min(256) {
            let _ = br.se()?;
        }
    }
    let _max_num_ref_frames = br.ue()?;
    let _gaps_in_frame_num = br.u1()?;
    let width_mbs = br.ue()?.saturating_add(1);
    let height_map_units = br.ue()?.saturating_add(1);
    let frame_mbs_only = br.u1()?;
    if frame_mbs_only == 0 {
        let _mb_adaptive = br.u1()?;
    }
    let _direct_8x8 = br.u1()?;
    let cropping = br.u1()?;
    let mut crop = [0u32; 4];
    if cropping == 1 {
        for c in crop.iter_mut() {
            *c = br.ue()?;
        }
    }
    let (sub_w, sub_h) = match chroma_format_idc {
        1 => (2u32, 2u32),
        2 => (2, 1),
        _ => (1, 1),
    };
    let crop_x = sub_w;
    let crop_y = sub_h * (2 - frame_mbs_only);
    let width = width_mbs
        .saturating_mul(16)
        .saturating_sub((crop[0] + crop[1]).saturating_mul(crop_x));
    let height = height_map_units
        .saturating_mul(16)
        .saturating_mul(2 - frame_mbs_only)
        .saturating_sub((crop[2] + crop[3]).saturating_mul(crop_y));
    if width == 0 || height == 0 || width > 16_384 || height > 16_384 {
        return None;
    }
    Some(SpsInfo {
        profile,
        compat,
        level,
        width,
        height,
    })
}

// ============================================================
// MP4 写入（单视频轨，时间基 1ms）
// ============================================================
const MP4_TIMESCALE: u32 = 1000;
const MATRIX: [u32; 9] = [
    0x0001_0000,
    0,
    0,
    0,
    0x0001_0000,
    0,
    0,
    0,
    0x4000_0000,
];

struct Mp4Sample {
    offset: u64,
    size: u32,
    dur: u32,
    key: bool,
}

/// 单段 MP4（H.264 AVCC，不转码）。
///
/// 写入顺序：`ftyp` → `mdat`（占位 size，样本边到边追加）→ 收尾时回填 size 并追加 `moov`。
/// 因此录制期间常驻内存只有每样本 24 字节的元信息，不缓存码流。
pub struct Mp4Writer {
    pub path: PathBuf,
    file: BufWriter<File>,
    width: u32,
    height: u32,
    sps: Vec<Vec<u8>>,
    pps: Vec<Vec<u8>>,
    samples: Vec<Mp4Sample>,
    last_ts: Option<u32>,
    last_dur: u32,
    mdat_pos: u64,
    payload_start: u64,
    payload_bytes: u64,
}

impl Mp4Writer {
    fn create(path: &Path) -> Result<Self> {
        let f = File::create(path).with_context(|| format!("创建 {} 失败", path.display()))?;
        let mut file = BufWriter::new(f);
        let ftyp = build_ftyp();
        file.write_all(&ftyp)?;
        let mdat_pos = ftyp.len() as u64;
        // mdat 头先占位，收尾回填
        file.write_all(&[0u8; 8])?;
        file.flush()?;
        Ok(Self {
            path: path.to_path_buf(),
            file,
            width: 1920,
            height: 1080,
            sps: Vec::new(),
            pps: Vec::new(),
            samples: Vec::new(),
            last_ts: None,
            last_dur: 33,
            mdat_pos,
            payload_start: mdat_pos + 8,
            payload_bytes: 0,
        })
    }

    pub fn bytes_written(&self) -> u64 {
        self.payload_start + self.payload_bytes
    }

    /// 这一帧是否携带了与当前段不同的 SPS/PPS（分辨率/档位切换 → 换段）
    pub fn params_changed_by(&self, data: &[u8]) -> bool {
        if self.sps.is_empty() {
            return false;
        }
        for nal in split_annex_b(data) {
            match nal_type(&nal) {
                7 => {
                    if self.sps.first().map(|s| s.as_slice()) != Some(nal) {
                        return true;
                    }
                }
                8 => {
                    if self.pps.first().map(|s| s.as_slice()) != Some(nal) {
                        return true;
                    }
                }
                _ => {}
            }
        }
        false
    }

    pub fn samples(&self) -> usize {
        self.samples.len()
    }

    /// 追加一帧（Annex-B）。返回是否真的写入了片数据（纯参数集帧返回 false）。
    fn push_au(&mut self, data: &[u8], key: bool, ts_ms: u32) -> Result<bool> {
        let mut sample = Vec::with_capacity(data.len() + 16);
        let mut has_slice = false;
        for nal in split_annex_b(data) {
            match nal_type(&nal) {
                7 => self.note_sps(nal),
                8 => self.note_pps(nal),
                _ => {}
            }
            // 参数集也保留在码流内（带宽内参数集），播放器/ffmpeg 都能处理
            if nal.len() > 4 || nal_type(nal) != 7 {
                sample.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                sample.extend_from_slice(nal);
                if matches!(nal_type(nal), 1 | 5) {
                    has_slice = true;
                }
            }
        }
        if sample.is_empty() {
            return Ok(false);
        }
        // 时长：用相邻两帧的采集时间差（回绕/异常时钳到 1..=1000ms）
        if let Some(prev) = self.last_ts {
            let delta = ts_ms.saturating_sub(prev).clamp(1, 1000);
            self.last_dur = delta;
            if let Some(last) = self.samples.last_mut() {
                last.dur = delta;
            }
        }
        self.last_ts = Some(ts_ms);
        let offset = self.payload_start + self.payload_bytes;
        self.file.write_all(&sample)?;
        self.payload_bytes += sample.len() as u64;
        self.samples.push(Mp4Sample {
            offset,
            size: sample.len() as u32,
            dur: self.last_dur,
            key,
        });
        // 参数集-only 帧也已落盘（作为码流内参数集），同样算一次写入
        Ok(has_slice || !self.samples.is_empty())
    }

    fn note_sps(&mut self, nal: &[u8]) {
        if let Some(info) = parse_sps(nal) {
            self.width = info.width;
            self.height = info.height;
        }
        if self.sps.is_empty() {
            self.sps.push(nal.to_vec());
        } else {
            self.sps[0] = nal.to_vec();
        }
    }

    fn note_pps(&mut self, nal: &[u8]) {
        if self.pps.is_empty() {
            self.pps.push(nal.to_vec());
        } else {
            self.pps[0] = nal.to_vec();
        }
    }

    /// 收尾：回填 mdat、写 moov。返回是否产出了可用文件（无样本时删除空文件并返回 false）。
    fn finish(&mut self) -> Result<bool> {
        if self.samples.is_empty() || self.sps.is_empty() || self.pps.is_empty() {
            let path = self.path.clone();
            drop(std::mem::replace(&mut self.file, BufWriter::new(File::create(&path)?)));
            let _ = std::fs::remove_file(&path);
            return Ok(false);
        }
        // 最后一帧沿用上一段时长（默认 33ms ≈ 30fps）
        self.file.flush()?;
        let mdat_size = self.payload_bytes + 8;
        self.file.seek(SeekFrom::Start(self.mdat_pos))?;
        self.file
            .write_all(&((mdat_size as u32).to_be_bytes()))?;
        self.file.write_all(b"mdat")?;
        self.file.seek(SeekFrom::Start(self.mdat_pos + mdat_size))?;
        let duration: u32 = self.samples.iter().map(|s| s.dur).sum();
        let moov = self.build_moov(duration.max(1));
        self.file.write_all(&moov)?;
        self.file.flush()?;
        self.file.get_ref().sync_all().ok();
        Ok(true)
    }

    fn build_moov(&self, duration: u32) -> Vec<u8> {
        // —— mvhd ——
        let mut mvhd = Vec::new();
        push_u32(&mut mvhd, 0); // creation_time
        push_u32(&mut mvhd, 0); // modification_time
        push_u32(&mut mvhd, MP4_TIMESCALE);
        push_u32(&mut mvhd, duration);
        push_u32(&mut mvhd, 0x0001_0000); // rate 1.0
        push_u16(&mut mvhd, 0x0100); // volume 1.0
        push_u16(&mut mvhd, 0);
        push_u32(&mut mvhd, 0); // reserved
        push_u32(&mut mvhd, 0);
        for m in MATRIX {
            push_u32(&mut mvhd, m);
        }
        for _ in 0..6 {
            push_u32(&mut mvhd, 0);
        }
        push_u32(&mut mvhd, 2); // next_track_id
        let mvhd = full_box(b"mvhd", 0, 0, &mvhd);

        // —— tkhd ——
        let mut tkhd = Vec::new();
        push_u32(&mut tkhd, 0); // creation
        push_u32(&mut tkhd, 0); // modification
        push_u32(&mut tkhd, 1); // track_id
        push_u32(&mut tkhd, 0); // reserved
        push_u32(&mut tkhd, duration);
        push_u32(&mut tkhd, 0); // reserved
        push_u32(&mut tkhd, 0);
        push_u16(&mut tkhd, 0); // layer
        push_u16(&mut tkhd, 0); // alternate_group
        push_u16(&mut tkhd, 0); // volume（视频为 0）
        push_u16(&mut tkhd, 0); // reserved
        for m in MATRIX {
            push_u32(&mut tkhd, m);
        }
        push_u32(&mut tkhd, self.width << 16);
        push_u32(&mut tkhd, self.height << 16);
        let tkhd = full_box(b"tkhd", 0, 0x0000_0007, &tkhd);

        // —— mdhd ——
        let mut mdhd = Vec::new();
        push_u32(&mut mdhd, 0);
        push_u32(&mut mdhd, 0);
        push_u32(&mut mdhd, MP4_TIMESCALE);
        push_u32(&mut mdhd, duration);
        push_u16(&mut mdhd, 0x55c4); // language = "und"
        push_u16(&mut mdhd, 0);
        let mdhd = full_box(b"mdhd", 0, 0, &mdhd);

        // —— hdlr ——
        let mut hdlr = Vec::new();
        push_u32(&mut hdlr, 0); // pre_defined
        hdlr.extend_from_slice(b"vide");
        hdlr.extend_from_slice(&[0u8; 12]); // reserved
        hdlr.extend_from_slice(b"Rebleach H.264\0");
        let hdlr = full_box(b"hdlr", 0, 0, &hdlr);

        // —— vmhd ——
        let mut vmhd = Vec::new();
        push_u16(&mut vmhd, 0); // graphicsmode
        push_u16(&mut vmhd, 0);
        push_u16(&mut vmhd, 0);
        push_u16(&mut vmhd, 0); // opcolor
        let vmhd = full_box(b"vmhd", 0, 1, &vmhd);

        // —— dinf / dref ——
        let url = full_box(b"url ", 0, 1, &[]);
        let mut dref_p = Vec::new();
        push_u32(&mut dref_p, 1);
        dref_p.extend_from_slice(&url);
        let dref = full_box(b"dref", 0, 0, &dref_p);
        let dinf = container(b"dinf", &[dref]);

        // —— stbl ——
        let stsd = self.build_stsd();
        let stts = self.build_stts();
        let stsc = self.build_stsc();
        let stsz = self.build_stsz();
        let stco = self.build_stco();
        let mut stbl_children = vec![stsd, stts, stsc, stsz, stco];
        if let Some(stss) = self.build_stss() {
            stbl_children.push(stss);
        }
        let stbl = container(b"stbl", &stbl_children);

        let minf = container(b"minf", &[vmhd, dinf, stbl]);
        let mdia = container(b"mdia", &[mdhd, hdlr, minf]);
        let trak = container(b"trak", &[tkhd, mdia]);
        container(b"moov", &[mvhd, trak])
    }

    fn build_stsd(&self) -> Vec<u8> {
        let sps = &self.sps[0];
        let mut avcc = Vec::new();
        avcc.push(1); // configurationVersion
        avcc.push(*sps.get(1).unwrap_or(&0x42));
        avcc.push(*sps.get(2).unwrap_or(&0));
        avcc.push(*sps.get(3).unwrap_or(&0x1f));
        avcc.push(0xff); // lengthSizeMinusOne = 3
        avcc.push(0xe0 | (self.sps.len() as u8 & 0x1f));
        for s in &self.sps {
            push_u16(&mut avcc, s.len() as u16);
            avcc.extend_from_slice(s);
        }
        avcc.push(self.pps.len() as u8);
        for p in &self.pps {
            push_u16(&mut avcc, p.len() as u16);
            avcc.extend_from_slice(p);
        }
        let avcc = boxed(b"avcC", &avcc);

        let mut e = Vec::new();
        e.extend_from_slice(&[0u8; 6]); // reserved
        push_u16(&mut e, 1); // data_reference_index
        push_u16(&mut e, 0); // pre_defined
        push_u16(&mut e, 0); // reserved
        push_u32(&mut e, 0);
        push_u32(&mut e, 0);
        push_u32(&mut e, 0);
        push_u16(&mut e, self.width as u16);
        push_u16(&mut e, self.height as u16);
        push_u32(&mut e, 0x0048_0000); // 72 dpi
        push_u32(&mut e, 0x0048_0000);
        push_u32(&mut e, 0);
        push_u16(&mut e, 1); // frame_count
        let mut name = [0u8; 32];
        let label = b"Rebleach H.264";
        name[0] = label.len() as u8;
        name[1..1 + label.len()].copy_from_slice(label);
        e.extend_from_slice(&name);
        push_u16(&mut e, 0x0018); // depth
        push_u16(&mut e, 0xffff); // pre_defined = -1
        e.extend_from_slice(&avcc);
        let avc1 = boxed(b"avc1", &e);

        let mut p = Vec::new();
        push_u32(&mut p, 1); // entry_count
        p.extend_from_slice(&avc1);
        full_box(b"stsd", 0, 0, &p)
    }

    fn build_stts(&self) -> Vec<u8> {
        // 连续相同时长的样本合并成一条记录
        let mut runs: Vec<(u32, u32)> = Vec::new();
        for s in &self.samples {
            match runs.last_mut() {
                Some((count, delta)) if *delta == s.dur => *count += 1,
                _ => runs.push((1, s.dur)),
            }
        }
        let mut p = Vec::new();
        push_u32(&mut p, runs.len() as u32);
        for (count, delta) in runs {
            push_u32(&mut p, count);
            push_u32(&mut p, delta);
        }
        full_box(b"stts", 0, 0, &p)
    }

    fn build_stss(&self) -> Option<Vec<u8>> {
        let keys: Vec<u32> = self
            .samples
            .iter()
            .enumerate()
            .filter(|(_, s)| s.key)
            .map(|(i, _)| (i + 1) as u32)
            .collect();
        if keys.len() == self.samples.len() {
            return None; // 全是同步样本，按规范可省略 stss
        }
        let mut p = Vec::new();
        push_u32(&mut p, keys.len() as u32);
        for k in keys {
            push_u32(&mut p, k);
        }
        Some(full_box(b"stss", 0, 0, &p))
    }

    fn build_stsc(&self) -> Vec<u8> {
        // 样本全部连续写在同一块里：1 条记录即可
        let mut p = Vec::new();
        push_u32(&mut p, 1); // entry_count
        push_u32(&mut p, 1); // first_chunk
        push_u32(&mut p, self.samples.len() as u32); // samples_per_chunk
        push_u32(&mut p, 1); // sample_description_index
        full_box(b"stsc", 0, 0, &p)
    }

    fn build_stsz(&self) -> Vec<u8> {
        let mut p = Vec::new();
        push_u32(&mut p, 0); // sample_size（0 = 逐样本给）
        push_u32(&mut p, self.samples.len() as u32);
        for s in &self.samples {
            push_u32(&mut p, s.size);
        }
        full_box(b"stsz", 0, 0, &p)
    }

    fn build_stco(&self) -> Vec<u8> {
        let first = self.samples.first().map(|s| s.offset).unwrap_or(0);
        let mut p = Vec::new();
        push_u32(&mut p, 1); // entry_count
        push_u32(&mut p, first as u32);
        full_box(b"stco", 0, 0, &p)
    }
}

// ============================================================
// 音频：Ogg Opus / WAV（按线上格式，不转码）
// ============================================================
enum AudioSink {
    /// AFOP Opus 包直通（旧 DataChannel 路径、本构建启用 opus 时对端发的）
    Ogg(OggOpusWriter),
    /// 裸 s16le PCM → WAV（无 libopus 时的 RBF1 落盘）
    Wav(WavWriter),
    /// 裸 s16le PCM → 现场 Opus 编码 → Ogg（启用 `opus` feature 时）
    OpusEnc {
        ogg: OggOpusWriter,
        enc: crate::audio_codec::OpusEncoder,
        channels: u16,
        /// 不足一帧（20ms）的余量
        pending: Vec<i16>,
    },
}

impl AudioSink {
    /// `hint=Some((rate, channels))`：RBF1 的裸 PCM，格式由帧头给出；
    /// `None`：旧 DataChannel 包，按 `AFOP` 魔数自行判断。
    fn open(
        dir: &Path,
        stem: &str,
        first: &[u8],
        hint: Option<(u32, u16)>,
    ) -> Result<Self> {
        if let Some((rate, channels)) = hint {
            // 有 libopus 就转 Opus/Ogg（体积小），否则按契约直接写 WAV
            match crate::audio_codec::OpusEncoder::new(channels) {
                Ok(enc) => {
                    let path = dir.join(format!("{stem}.ogg"));
                    info!(
                        "🎧 音频录制（RBF1 {rate}Hz {channels}ch PCM → Opus/Ogg）→ {}",
                        path.display()
                    );
                    return Ok(AudioSink::OpusEnc {
                        ogg: OggOpusWriter::create(&path, channels as u8)?,
                        enc,
                        channels,
                        pending: Vec::new(),
                    });
                }
                Err(e) => {
                    info!(
                        "🎧 本构建无 Opus 编码器（{e}），RBF1 音频写 WAV（{rate}Hz {channels}ch）"
                    );
                }
            }
            let path = dir.join(format!("{stem}.wav"));
            info!(
                "🎧 音频录制（RBF1 {rate}Hz {channels}ch PCM → WAV）→ {}",
                path.display()
            );
            return Ok(AudioSink::Wav(WavWriter::create(&path, rate, channels)?));
        }
        let frame = crate::audio_codec::parse_frame(first);
        match frame.header.codec {
            crate::audio_codec::Codec::Opus => {
                let path = dir.join(format!("{stem}.ogg"));
                info!("🎧 音频录制（Opus）→ {}", path.display());
                Ok(AudioSink::Ogg(OggOpusWriter::create(&path, 1)?))
            }
            _ => {
                let path = dir.join(format!("{stem}.wav"));
                info!("🎧 音频录制（PCM16）→ {}", path.display());
                Ok(AudioSink::Wav(WavWriter::create(
                    &path,
                    crate::audio_codec::PCM_SAMPLE_RATE,
                    1,
                )?))
            }
        }
    }

    fn push(&mut self, data: &[u8], rate: u16, channels: u16) -> Result<()> {
        match self {
            AudioSink::Ogg(w) => {
                let frame = crate::audio_codec::parse_frame(data);
                if !frame.payload.is_empty() {
                    w.push(frame.payload)?;
                } else {
                    // DTX 静音包：没有负载也要推进时间轴
                    w.push_silence();
                }
                Ok(())
            }
            AudioSink::Wav(w) => {
                if rate > 0 {
                    // RBF1：本身就是 s16le
                    w.push(data)
                } else {
                    w.push(crate::audio_codec::parse_frame(data).payload)
                }
            }
            AudioSink::OpusEnc {
                ogg,
                enc,
                channels: ch,
                pending,
            } => {
                let src_ch = if channels > 0 {
                    channels as usize
                } else {
                    (*ch).max(1) as usize
                };
                pending.extend(crate::audio_codec::bytes_to_pcm(data));
                let frame_len =
                    crate::audio_codec::frame_samples(crate::audio_codec::OPUS_SAMPLE_RATE)
                        * src_ch;
                while pending.len() >= frame_len {
                    let frame: Vec<i16> = pending.drain(..frame_len).collect();
                    match enc.encode(&frame) {
                        Ok(Some(pkt)) => ogg.push(&pkt)?,
                        Ok(None) => ogg.push_silence(), // DTX：推进时间轴
                        Err(e) => return Err(e),
                    }
                }
                Ok(())
            }
        }
    }

    fn bytes(&self) -> u64 {
        match self {
            AudioSink::Ogg(w) => w.bytes,
            AudioSink::Wav(w) => w.bytes,
            AudioSink::OpusEnc { ogg, .. } => ogg.bytes,
        }
    }

    fn finish(self) -> Result<()> {
        match self {
            AudioSink::Ogg(mut w) => w.finish(),
            AudioSink::Wav(mut w) => w.finish(),
            AudioSink::OpusEnc { mut ogg, .. } => ogg.finish(),
        }
    }
}

/// 最小 Ogg Opus 封装：OpusHead + OpusTags + 每包一页（20ms → granule +960）
struct OggOpusWriter {
    file: BufWriter<File>,
    serial: u32,
    page_seq: u32,
    granule: u64,
    bytes: u64,
}

impl OggOpusWriter {
    fn create(path: &Path, channels: u8) -> Result<Self> {
        let f = File::create(path).with_context(|| format!("创建 {} 失败", path.display()))?;
        let mut w = Self {
            file: BufWriter::new(f),
            serial: rand_u32(),
            page_seq: 0,
            granule: 0,
            bytes: 0,
        };
        let mut head = Vec::new();
        head.extend_from_slice(b"OpusHead");
        head.push(1); // version
        head.push(channels.max(1)); // channel count
        push_u16(&mut head, 0); // pre-skip
        push_u32(&mut head, crate::audio_codec::OPUS_SAMPLE_RATE);
        push_u16(&mut head, 0); // output gain
        head.push(0); // mapping family
        w.write_page(&head, true, 0)?;
        let mut tags = Vec::new();
        tags.extend_from_slice(b"OpusTags");
        let vendor = b"rebleach-recorder";
        push_u32(&mut tags, vendor.len() as u32);
        tags.extend_from_slice(vendor);
        push_u32(&mut tags, 0); // user comment count
        w.write_page(&tags, false, 0)?;
        Ok(w)
    }

    fn push_silence(&mut self) {
        let step = crate::audio_codec::frame_samples(crate::audio_codec::OPUS_SAMPLE_RATE) as u64;
        self.granule = self.granule.saturating_add(step);
    }

    fn push(&mut self, packet: &[u8]) -> Result<()> {
        let step = crate::audio_codec::frame_samples(crate::audio_codec::OPUS_SAMPLE_RATE) as u64;
        self.granule = self.granule.saturating_add(step);
        let granule = self.granule;
        self.write_page(packet, false, granule)
    }

    fn write_page(&mut self, payload: &[u8], bos: bool, granule: u64) -> Result<()> {
        let mut lacing = Vec::new();
        let mut left = payload.len();
        loop {
            if left >= 255 {
                lacing.push(255u8);
                left -= 255;
            } else {
                lacing.push(left as u8);
                break;
            }
        }
        if lacing.len() > 255 {
            return Err(anyhow!("音频包过大，Ogg 单页装不下"));
        }
        let mut page = Vec::with_capacity(27 + lacing.len() + payload.len());
        page.extend_from_slice(b"OggS");
        page.push(0); // version
        page.push(if bos { 0x02 } else { 0x00 }); // header_type
        page.extend_from_slice(&granule.to_le_bytes());
        page.extend_from_slice(&self.serial.to_le_bytes());
        page.extend_from_slice(&self.page_seq.to_le_bytes());
        page.extend_from_slice(&0u32.to_le_bytes()); // crc（稍后回填）
        page.push(lacing.len() as u8);
        page.extend_from_slice(&lacing);
        page.extend_from_slice(payload);
        let crc = ogg_crc(&page);
        page[22..26].copy_from_slice(&crc.to_le_bytes());
        self.file.write_all(&page)?;
        self.bytes += page.len() as u64;
        self.page_seq = self.page_seq.wrapping_add(1);
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        self.file.flush()?;
        self.file.get_ref().sync_all().ok();
        Ok(())
    }
}

/// 最小 WAV（PCM16 LE）
struct WavWriter {
    file: BufWriter<File>,
    data_bytes: u64,
    bytes: u64,
}

impl WavWriter {
    fn create(path: &Path, sample_rate: u32, channels: u16) -> Result<Self> {
        let f = File::create(path).with_context(|| format!("创建 {} 失败", path.display()))?;
        let mut file = BufWriter::new(f);
        let header = wav_header(sample_rate, channels, 0);
        file.write_all(&header)?;
        Ok(Self {
            file,
            data_bytes: 0,
            bytes: header.len() as u64,
        })
    }

    fn push(&mut self, pcm: &[u8]) -> Result<()> {
        if pcm.is_empty() {
            return Ok(());
        }
        self.file.write_all(pcm)?;
        self.data_bytes += pcm.len() as u64;
        self.bytes += pcm.len() as u64;
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        self.file.flush()?;
        let total = self.data_bytes;
        self.file.seek(SeekFrom::Start(4))?;
        self.file.write_all(&((total + 36) as u32).to_le_bytes())?;
        self.file.seek(SeekFrom::Start(40))?;
        self.file.write_all(&(total as u32).to_le_bytes())?;
        self.file.seek(SeekFrom::Start(44 + total))?;
        self.file.flush()?;
        self.file.get_ref().sync_all().ok();
        Ok(())
    }
}

fn wav_header(sample_rate: u32, channels: u16, data_bytes: u32) -> Vec<u8> {
    let bits = 16u16;
    let block_align = channels * bits / 8;
    let byte_rate = sample_rate * block_align as u32;
    let mut h = Vec::with_capacity(44);
    h.extend_from_slice(b"RIFF");
    h.extend_from_slice(&(data_bytes + 36).to_le_bytes());
    h.extend_from_slice(b"WAVEfmt ");
    h.extend_from_slice(&16u32.to_le_bytes());
    h.extend_from_slice(&1u16.to_le_bytes()); // PCM
    h.extend_from_slice(&channels.to_le_bytes());
    h.extend_from_slice(&sample_rate.to_le_bytes());
    h.extend_from_slice(&byte_rate.to_le_bytes());
    h.extend_from_slice(&block_align.to_le_bytes());
    h.extend_from_slice(&bits.to_le_bytes());
    h.extend_from_slice(b"data");
    h.extend_from_slice(&data_bytes.to_le_bytes());
    h
}

/// Ogg 页校验：CRC-32（多项式 0x04c11db7，无反射，初值 0）
fn ogg_crc(data: &[u8]) -> u32 {
    let mut crc: u32 = 0;
    for &b in data {
        crc ^= (b as u32) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 {
                (crc << 1) ^ 0x04c1_1db7
            } else {
                crc << 1
            };
        }
    }
    crc
}

// ============================================================
// 审计日志（JSONL）
// ============================================================
struct AuditLog {
    file: BufWriter<File>,
}

impl AuditLog {
    fn open(dir: &Path) -> Result<Self> {
        let path = dir.join("audit.jsonl");
        let f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("打开审计日志失败: {}", path.display()))?;
        Ok(Self {
            file: BufWriter::new(f),
        })
    }

    fn write(&mut self, event: &str, detail: &str) {
        let line = serde_json::json!({
            "ts": unix_ms(),
            "event": event,
            "detail": detail,
        });
        if writeln!(self.file, "{line}").is_err() {
            return;
        }
        let _ = self.file.flush();
    }
}

// ============================================================
// 工具
// ============================================================
fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 文件名时间戳：`20261217-111322`
fn timestamp_tag() -> String {
    let secs = unix_ms() / 1000;
    let (y, mo, d, h, mi, s) = civil_time(secs as i64);
    format!("{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}")
}

/// UTC 时间拆分（不引入 chrono：只需要文件名用）
fn civil_time(secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // Howard Hinnant 的 civil_from_days
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32, h as u32, mi as u32, s as u32)
}

fn rand_u32() -> u32 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u64(unix_ms());
    h.finish() as u32
}

fn push_u16(v: &mut Vec<u8>, x: u16) {
    v.extend_from_slice(&x.to_be_bytes());
}

fn push_u32(v: &mut Vec<u8>, x: u32) {
    v.extend_from_slice(&x.to_be_bytes());
}

/// 组装一个 box（`kinds` 为 4 字节类型）
fn boxed(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(8 + payload.len());
    v.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
    v.extend_from_slice(kind);
    v.extend_from_slice(payload);
    v
}

/// full box：version(1) + flags(3) + payload
fn full_box(kind: &[u8; 4], version: u8, flags: u32, payload: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(4 + payload.len());
    p.push(version);
    p.extend_from_slice(&(flags & 0x00ff_ffff).to_be_bytes()[1..]);
    p.extend_from_slice(payload);
    boxed(kind, &p)
}

/// 容器 box：仅拼接子 box
fn container(kind: &[u8; 4], children: &[Vec<u8>]) -> Vec<u8> {
    let mut payload = Vec::new();
    for c in children {
        payload.extend_from_slice(c);
    }
    boxed(kind, &payload)
}

fn build_ftyp() -> Vec<u8> {
    let mut p = Vec::new();
    p.extend_from_slice(b"isom");
    push_u32(&mut p, 0x0000_0200);
    p.extend_from_slice(b"isom");
    p.extend_from_slice(b"iso2");
    p.extend_from_slice(b"avc1");
    p.extend_from_slice(b"mp41");
    boxed(b"ftyp", &p)
}

// ============================================================
// 测试
// ============================================================
#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "rbrec-{}-{}-{}",
            tag,
            std::process::id(),
            unix_ms()
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    /// 按 SPS 语法写一段最小可解析的 SPS（baseline + frame_mbs_only）
    fn make_sps(width: u32, height: u32) -> Vec<u8> {
        struct Bw {
            bits: Vec<u8>,
        }
        impl Bw {
            fn u1(&mut self, b: u32) {
                self.bits.push((b & 1) as u8);
            }
            fn u(&mut self, v: u32, n: u32) {
                for i in (0..n).rev() {
                    self.u1((v >> i) & 1);
                }
            }
            fn ue(&mut self, v: u32) {
                let n = 32 - (v + 1).leading_zeros();
                for _ in 0..n - 1 {
                    self.u1(0);
                }
                self.u(1, 1);
                self.u(v + 1 - (1 << (n - 1)), n - 1);
            }
        }
        let mut w = Bw { bits: Vec::new() };
        w.u(66, 8); // profile_idc = baseline
        w.u(0, 8); // constraint flags
        w.u(31, 8); // level
        w.ue(0); // sps id
        w.ue(0); // log2_max_frame_num_minus4
        w.ue(0); // pic_order_cnt_type
        w.ue(0); // log2_max_pic_order_cnt_lsb_minus4
        w.ue(1); // max_num_ref_frames
        w.u1(0); // gaps_in_frame_num
        let pad_h = height.div_ceil(16) * 16;
        // 4:2:0 + frame_mbs_only 时 crop_unit_y = 2
        let crop_bottom = (pad_h - height) / 2;
        w.ue(width / 16 - 1);
        w.ue(pad_h / 16 - 1);
        w.u1(1); // frame_mbs_only
        w.u1(1); // direct_8x8
        if crop_bottom > 0 {
            w.u1(1); // frame_cropping
            w.ue(0); // left
            w.ue(0); // right
            w.ue(0); // top
            w.ue(crop_bottom);
        } else {
            w.u1(0);
        }
        w.u1(0); // vui
        w.u1(1); // rbsp_stop_bit
        while w.bits.len() % 8 != 0 {
            w.u1(0);
        }
        let mut out = vec![0x67u8];
        let mut byte = 0u8;
        for (i, b) in w.bits.iter().enumerate() {
            byte = (byte << 1) | *b;
            if i % 8 == 7 {
                out.push(byte);
                byte = 0;
            }
        }
        out
    }

    fn make_annex_b(nals: &[&[u8]]) -> Vec<u8> {
        let mut v = Vec::new();
        for (i, nal) in nals.iter().enumerate() {
            if i == 0 {
                v.extend_from_slice(&[0, 0, 0, 1]);
            } else {
                v.extend_from_slice(&[0, 0, 1]);
            }
            v.extend_from_slice(nal);
        }
        v
    }

    fn dummy_slice(nal_type_byte: u8, len: usize) -> Vec<u8> {
        let mut v = vec![nal_type_byte];
        v.extend((1..len).map(|i| (i % 251) as u8));
        v
    }

    #[test]
    fn annex_b_split_handles_both_start_codes() {
        let a = dummy_slice(0x65, 8);
        let b = dummy_slice(0x41, 5);
        let stream = make_annex_b(&[&a, &b]);
        let nals = split_annex_b(&stream);
        assert_eq!(nals.len(), 2);
        assert_eq!(nal_type(nals[0]), 5);
        assert_eq!(nals[0], &a[..]);
        assert_eq!(nal_type(nals[1]), 1);
        assert_eq!(nals[1], &b[..]);
    }

    #[test]
    fn sps_dimensions_are_parsed() {
        for (w, h) in [(1280u32, 720u32), (640, 360), (1920, 1080)] {
            let sps = make_sps(w, h);
            let info = parse_sps(&sps).expect("SPS 应可解析");
            assert_eq!((info.width, info.height), (w, h), "SPS 宽高解析错误");
        }
        // 非 SPS NAL 必须拒绝
        assert!(parse_sps(&[0x41, 0, 0, 0]).is_none());
    }

    #[test]
    fn mp4_boxes_are_consistent() {
        let dir = tmp_dir("mp4");
        let path = dir.join("a.mp4");
        let sps = make_sps(1280, 720);
        let pps = vec![0x68u8, 0xce, 0x3c, 0x80];
        let idr = dummy_slice(0x65, 300);
        let p1 = dummy_slice(0x41, 100);
        let p2 = dummy_slice(0x41, 120);
        let mut w = Mp4Writer::create(&path).unwrap();
        assert!(w.push_au(&make_annex_b(&[&sps, &pps, &idr]), true, 0).unwrap());
        assert!(w.push_au(&make_annex_b(&[&p1]), false, 33).unwrap());
        assert!(w.push_au(&make_annex_b(&[&p2]), false, 66).unwrap());
        assert_eq!(w.samples(), 3);
        assert!(w.finish().unwrap());

        let data = std::fs::read(&path).unwrap();
        // 顶层 box 顺序：ftyp → mdat → moov，且长度自洽
        let mut pos = 0usize;
        let mut kinds = Vec::new();
        while pos + 8 <= data.len() {
            let size = u32::from_be_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
            let kind = String::from_utf8_lossy(&data[pos + 4..pos + 8]).to_string();
            assert!(size >= 8 && pos + size <= data.len(), "box {kind} 长度非法");
            kinds.push(kind);
            pos += size;
        }
        assert_eq!(kinds, vec!["ftyp", "mdat", "moov"]);
        assert_eq!(pos, data.len(), "box 应恰好铺满整个文件");

        // moov 里必须含 avc1/avcC/stsz/stco/stts
        for needle in [b"avc1".as_slice(), b"avcC", b"stsz", b"stco", b"stts"] {
            assert!(
                data.windows(needle.len()).any(|w| w == needle),
                "moov 缺少 {}",
                String::from_utf8_lossy(needle)
            );
        }
        // stsz 样本数 = 3（full box 偏移：8 头 + 4 verflags + 4 sample_size）
        let stsz = find_box(&data, b"stsz").expect("应有 stsz");
        let count = u32::from_be_bytes(stsz[16..20].try_into().unwrap());
        assert_eq!(count, 3);
        // avc1 宽高 = SPS 解析值
        let avc1 = find_box(&data, b"avc1").expect("应有 avc1");
        let width = u16::from_be_bytes(avc1[8 + 24..8 + 26].try_into().unwrap());
        let height = u16::from_be_bytes(avc1[8 + 26..8 + 28].try_into().unwrap());
        assert_eq!((width, height), (1280, 720));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 在文件内容里找首个指定 type 的 box，返回完整 box（含 8 字节头）
    ///
    /// 测试用的简易扫描：box 类型前 4 字节必须是一个合法 size。
    /// （真正的递归遍历要处理 stsd 的 entry_count 等特例，这里不需要。）
    fn find_box<'a>(data: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
        let mut i = 0usize;
        while i + 8 <= data.len() {
            if &data[i + 4..i + 8] == kind {
                let size = u32::from_be_bytes(data[i..i + 4].try_into().ok()?) as usize;
                if size >= 8 && i + size <= data.len() {
                    return Some(&data[i..i + size]);
                }
            }
            i += 1;
        }
        None
    }

    #[test]
    fn fragmented_frames_reassemble_and_are_muxed() {
        // 端到端：媒体分片(+FEC) → MediaReassembler → Mp4Writer
        let dir = tmp_dir("frag");
        let path = dir.join("frag.mp4");
        let sps = make_sps(640, 360);
        let pps = vec![0x68u8, 0xee, 0x3c, 0x80];
        let idr = dummy_slice(0x65, crate::media::FRAG_BYTES * 3 + 11);
        let p1 = dummy_slice(0x41, crate::media::FRAG_BYTES + 5);
        let frames = [
            (make_annex_b(&[&sps, &pps, &idr]), true),
            (make_annex_b(&[&p1]), false),
        ];

        let mut mp4 = Mp4Writer::create(&path).unwrap();
        let mut re = crate::media::MediaReassembler::new();
        let mut ts = 0u32;
        for (idx, (frame, key)) in frames.iter().enumerate() {
            let msgs = crate::media::fragment_frame_with_fec(
                idx as u32 + 1,
                ts,
                *key,
                640,
                360,
                frame,
            );
            // 乱序喂入（模拟不可靠通道）
            let mut out = None;
            for m in msgs.iter().rev() {
                if let Some(f) = re.feed(m, ts as u64 + 1) {
                    out = Some(f);
                }
            }
            let reassembled = out.expect("分片应能重组出整帧");
            assert_eq!(reassembled[0] != 0, *key, "关键帧标记应保留");
            assert!(reassembled.len() > 1);
            assert!(
                mp4.push_au(&reassembled[1..], *key, re.last_capture_ts_ms())
                    .unwrap()
            );
            ts += 33;
        }
        assert_eq!(mp4.samples(), 2);
        assert!(mp4.finish().unwrap());
        let data = std::fs::read(&path).unwrap();
        assert_eq!(&data[..4], &32u32.to_be_bytes(), "应以 32 字节的 ftyp 开头");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn segment_waits_for_keyframe_and_rotates_on_param_change() {
        let dir = tmp_dir("seg");
        let cfg = RecordConfig {
            out_dir: dir.clone(),
            segment_secs: 0,
            segment_bytes: 0,
            queue_depth: 4,
        };
        let stats = RecordStats::default();
        let mut st = RecorderState::new(cfg);
        let sps_a = make_sps(640, 360);
        let sps_b = make_sps(1280, 720);
        let pps = vec![0x68u8, 0xce, 0x3c, 0x80];
        let idr = dummy_slice(0x65, 200);
        let p = dummy_slice(0x41, 100);

        // 先来 P 帧：必须被丢弃（等关键帧）
        assert!(!st.on_video(false, 0, &make_annex_b(&[&p]), &stats, None).unwrap());
        assert!(st.video.is_none(), "关键帧之前不得开文件");

        // 关键帧 → 开第一段
        assert!(
            st.on_video(true, 33, &make_annex_b(&[&sps_a, &pps, &idr]), &stats, None)
                .unwrap()
        );
        let first_stem = st.stem.clone().expect("应分配段名");
        assert!(st.on_video(false, 66, &make_annex_b(&[&p]), &stats, None).unwrap());
        assert_eq!(stats.frames_written.load(Ordering::Relaxed), 2);

        // 参数集变化 → 换段（新段名必须不同）
        assert!(
            st.on_video(true, 99, &make_annex_b(&[&sps_b, &pps, &idr]), &stats, None)
                .unwrap()
        );
        let second_stem = st.stem.clone().expect("新段应有段名");
        assert_ne!(first_stem, second_stem, "参数集变化必须换段");
        st.close_segment("test", &stats, None);
        assert_eq!(stats.segments.load(Ordering::Relaxed), 2);
        assert!(dir.join(format!("{first_stem}.mp4")).exists());
        assert!(dir.join(format!("{second_stem}.mp4")).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// RBF1 裸 PCM（48k/2ch）在无 opus 编码器时必须落成格式正确的 WAV
    #[cfg(not(feature = "opus"))]
    #[test]
    fn rbf1_pcm_audio_writes_wav_with_header_format() {
        let dir = tmp_dir("wav48");
        let stats = RecordStats::default();
        let mut st = RecorderState::new(RecordConfig {
            out_dir: dir.clone(),
            segment_secs: 0,
            segment_bytes: 0,
            queue_depth: 4,
        });
        // 20ms @48k 2ch = 960 样点 × 2ch × 2B = 3840B
        let pcm = vec![0x11u8; 3840];
        st.on_audio(&pcm, 48_000, 2, &stats).unwrap();
        st.on_audio(&pcm, 48_000, 2, &stats).unwrap();
        let stem = st.stem.clone().expect("音频应先分配段名");
        st.close_segment("test", &stats, None);
        let data = std::fs::read(dir.join(format!("{stem}.wav"))).expect("应生成 wav");
        assert_eq!(&data[..4], b"RIFF");
        assert_eq!(&data[8..12], b"WAVE");
        assert_eq!(u16::from_le_bytes([data[22], data[23]]), 2, "声道数应为 2");
        assert_eq!(
            u32::from_le_bytes([data[24], data[25], data[26], data[27]]),
            48_000,
            "采样率应取帧头"
        );
        assert_eq!(&data[36..40], b"data");
        assert_eq!(
            u32::from_le_bytes([data[40], data[41], data[42], data[43]]) as usize,
            2 * 3840,
            "data 长度应为两帧 s16le 之和"
        );
        assert_eq!(stats.audio_packets.load(Ordering::Relaxed), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ogg_opus_writer_emits_bos_and_granules() {
        let dir = tmp_dir("ogg");
        let path = dir.join("a.ogg");
        let mut w = OggOpusWriter::create(&path, 1).unwrap();
        for _ in 0..3 {
            w.push(&[0xf8, 0xff, 0xfe]).unwrap();
        }
        w.finish().unwrap();
        let data = std::fs::read(&path).unwrap();
        assert_eq!(&data[..4], b"OggS");
        assert!(data.windows(8).any(|x| x == b"OpusHead"), "缺 OpusHead");
        assert!(data.windows(8).any(|x| x == b"OpusTags"), "缺 OpusTags");
        // 页数 = OpusHead + OpusTags + 3 个音频页
        let pages = data.windows(4).filter(|x| *x == b"OggS").count();
        assert_eq!(pages, 5);
        // 最后一页 granule = 3 × 960（48kHz / 20ms）
        let mut pos = 0usize;
        let mut last_granule = 0u64;
        while pos + 27 <= data.len() {
            assert_eq!(&data[pos..pos + 4], b"OggS");
            last_granule = u64::from_le_bytes(data[pos + 6..pos + 14].try_into().unwrap());
            let segs = data[pos + 26] as usize;
            let mut payload = 0usize;
            for i in 0..segs {
                payload += data[pos + 27 + i] as usize;
            }
            pos += 27 + segs + payload;
        }
        assert_eq!(last_granule, 3 * 960);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wav_writer_patches_sizes() {
        let dir = tmp_dir("wav");
        let path = dir.join("a.wav");
        let mut w = WavWriter::create(&path, 16_000, 1).unwrap();
        let pcm = vec![0x11u8; 640];
        w.push(&pcm).unwrap();
        w.finish().unwrap();
        let data = std::fs::read(&path).unwrap();
        assert_eq!(&data[..4], b"RIFF");
        let riff = u32::from_le_bytes(data[4..8].try_into().unwrap());
        assert_eq!(riff as usize, data.len() - 8);
        let wave = u32::from_le_bytes(data[40..44].try_into().unwrap());
        assert_eq!(wave as usize, pcm.len());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recorder_thread_records_end_to_end() {
        // 句柄层：投递 → 线程写盘 → finish 收尾
        let dir = tmp_dir("e2e");
        let rec = Recorder::start(RecordConfig {
            out_dir: dir.clone(),
            segment_secs: 0,
            segment_bytes: 0,
            queue_depth: 16,
        })
        .unwrap();
        let sps = make_sps(320, 180);
        let pps = vec![0x68u8, 0xce, 0x3c, 0x80];
        let idr = dummy_slice(0x65, 128);
        rec.video(true, 0, make_annex_b(&[&sps, &pps, &idr]));
        rec.video(false, 33, make_annex_b(&[&dummy_slice(0x41, 64)]));
        rec.audio(b"AFOP\x01\x00\x00\x00\xf8\xff\xfe".to_vec());
        rec.audit("test_event", "hello");
        let stats = rec.finish();
        assert_eq!(stats.frames_written.load(Ordering::Relaxed), 2);
        assert_eq!(stats.segments.load(Ordering::Relaxed), 1);
        assert!(stats.audio_packets.load(Ordering::Relaxed) >= 1);
        let mp4: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().is_some_and(|x| x == "mp4"))
            .collect();
        assert_eq!(mp4.len(), 1, "应产出一个 MP4 分段");
        let audit = std::fs::read_to_string(dir.join("audit.jsonl")).unwrap();
        assert!(audit.contains("recorder_start"));
        assert!(audit.contains("segment_close"));
        assert!(audit.contains("test_event"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Ctrl+C 路径：先 `session_end()`（封段）再 `finish()`（退出），
    /// 产物必须仍然可播——MP4 有 moov、WAV 头大小回填正确，且不会多出空分段。
    #[test]
    fn session_end_then_finish_finalizes_containers() {
        let dir = tmp_dir("ctrlc");
        let rec = Recorder::start(RecordConfig {
            out_dir: dir.clone(),
            segment_secs: 0,
            segment_bytes: 0,
            queue_depth: 16,
        })
        .unwrap();
        let sps = make_sps(320, 180);
        let pps = vec![0x68u8, 0xce, 0x3c, 0x80];
        rec.video(
            true,
            0,
            make_annex_b(&[&sps, &pps, &dummy_slice(0x65, 128)]),
        );
        // RBF1 音频：20ms @48k 2ch = 3840B
        rec.audio_pcm(48_000, 2, vec![0x22u8; 3840]);
        rec.session_end(); // 相当于 Ctrl+C 时先停会话
        let stats = rec.finish(); // 再收尾写盘线程
        assert_eq!(stats.segments.load(Ordering::Relaxed), 1, "只应有一个分段");

        let mp4 = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|x| x == "mp4"))
            .expect("应产出 MP4");
        let data = std::fs::read(&mp4).unwrap();
        assert_eq!(&data[4..8], b"ftyp");
        assert!(data.windows(4).any(|w| w == b"moov"), "MP4 必须有 moov");

        #[cfg(not(feature = "opus"))]
        {
            let wav = std::fs::read_dir(&dir)
                .unwrap()
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .find(|p| p.extension().is_some_and(|x| x == "wav"))
                .expect("无 opus 时应写 WAV");
            let w = std::fs::read(&wav).unwrap();
            assert_eq!(
                u32::from_le_bytes([w[4], w[5], w[6], w[7]]) as usize,
                w.len() - 8,
                "RIFF 大小应在收尾时回填"
            );
            assert_eq!(
                u32::from_le_bytes([w[40], w[41], w[42], w[43]]) as usize,
                3840,
                "data 大小应在收尾时回填"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
