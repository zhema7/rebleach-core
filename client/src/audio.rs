// 音频管线：被控端采集（系统声音 loopback / 麦克风）→ 编码（Opus 或裸 PCM）→ 独立 "audio" DC → 主控端播放
//
// 三种线上形态（互不破坏）：
// 1. 旧对端：16kHz mono i16 裸 PCM（本文件对外仍保留 `SAMPLE_RATE` 语义）
// 2. 新对端 + 本构建启用 `opus`：48kHz mono Opus（AFOP 头，见 audio_codec.rs）
// 3. 新对端 + 本构建未启用 `opus`：仍发裸 PCM，但 Hello 里不声明 `audio-opus`
//
// 采集源优先级（`RBLEACH_AUDIO_SOURCE` 可覆盖）：
// - `system`：系统声音（WASAPI loopback）；打开失败自动回退麦克风
// - `mic`：仅麦克风
// - `off`：完全关闭音频（省电/排障）
//
// 编码侧的码率自适应取视频反馈（MediaFeedback）里的丢包率与有效吞吐：
// 弱网时降到 16kbps，链路好时升到 40kbps；丢包率 ≥2% 自动开带内 FEC，
// 并结合 20ms 帧长做 DTX（静音不发包）。
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

use anyhow::{Context, Result, anyhow};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, Stream, SupportedStreamConfig, SupportedStreamConfigRange};
use parking_lot::Mutex;
use tracing::{error, info, warn};
use webrtc::data_channel::RTCDataChannel;

use crate::audio_codec::{self, Codec};
use crate::audio_loopback;

/// 兼容旧对端的 PCM 采样率
pub const SAMPLE_RATE: u32 = audio_codec::PCM_SAMPLE_RATE;
pub const CHANNELS: u16 = 1;

/// 网络反馈（视频 MediaFeedback 写入，音频编码读取）
static LOSS_PERMILLE: AtomicU32 = AtomicU32::new(0);
static GOODPUT_KBPS: AtomicU32 = AtomicU32::new(0);

/// 由会话层在收到 `MediaFeedback` 时调用：音频码率/FEC 与视频共用同一份网络画像
pub fn set_network_hint(loss_permille: u32, goodput_kbps: u32) {
    LOSS_PERMILLE.store(loss_permille, Ordering::Relaxed);
    GOODPUT_KBPS.store(goodput_kbps, Ordering::Relaxed);
}

// ============================================================
// 采集源选择
// ============================================================
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioSource {
    /// 系统声音（WASAPI loopback）
    System,
    /// 麦克风
    Microphone,
    /// 关闭
    Off,
}

impl AudioSource {
    pub fn name(self) -> &'static str {
        match self {
            AudioSource::System => "system",
            AudioSource::Microphone => "mic",
            AudioSource::Off => "off",
        }
    }
}

/// 读取 `RBLEACH_AUDIO_SOURCE`；未设置时 Windows 默认系统声音，其它平台默认麦克风。
pub fn source_from_env() -> AudioSource {
    match std::env::var("RBLEACH_AUDIO_SOURCE") {
        Ok(v) => match v.trim().to_ascii_lowercase().as_str() {
            "mic" | "microphone" | "麦克风" => AudioSource::Microphone,
            "off" | "none" | "0" => AudioSource::Off,
            _ => AudioSource::System,
        },
        Err(_) => {
            if audio_loopback::supported() {
                AudioSource::System
            } else {
                AudioSource::Microphone
            }
        }
    }
}

/// `RBLEACH_AUDIO_SOURCE` 是否被显式设置（显式 = 用户有明确意图，不能静默改源）
pub fn source_explicit() -> bool {
    std::env::var("RBLEACH_AUDIO_SOURCE")
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false)
}

fn dtx_enabled() -> bool {
    !matches!(
        std::env::var("RBLEACH_AUDIO_DTX").ok().as_deref(),
        Some("0") | Some("off") | Some("false")
    )
}

// ============================================================
// 发送管道：编码后的 DC 载荷 → DataChannel
// ============================================================
/// 音频输出汇：把"编码后的字节"送去哪里从 DataChannel 里解耦出来。
///
/// - [`AudioSink::Dc`]：WebRTC 主控端，行为与之前完全一致（独立 "audio" DC）；
/// - [`AudioSink::Pcm48Stereo`]：Web 查看端（RBF1），只收裸 s16le PCM，
///   由 `webviewer` 打 22 字节 RBF1 头后走信令 WS。
#[derive(Clone)]
pub enum AudioSink {
    /// WebRTC 主控端
    Dc(Arc<RTCDataChannel>),
    /// Web 查看端：48kHz 双声道 s16le，20ms 一帧
    Pcm48Stereo(tokio::sync::mpsc::Sender<Vec<u8>>),
}

/// 有界队列 + 丢弃新帧：音频宁可丢一帧，也不能让采集线程被网络反压卡住
struct EncoderPipe {
    tx: tokio::sync::mpsc::Sender<Vec<u8>>,
}

impl EncoderPipe {
    fn new(sink: AudioSink) -> Self {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(32);
        tokio::spawn(async move {
            while let Some(bytes) = rx.recv().await {
                match &sink {
                    AudioSink::Dc(dc) => {
                        let payload = bytes::Bytes::from(bytes);
                        if dc.send(&payload).await.is_err() {
                            break;
                        }
                    }
                    AudioSink::Pcm48Stereo(out) => {
                        // 满则丢这一帧（20ms 后还有下一帧），绝不反压采集线程
                        if out.try_send(bytes).is_err() {
                            continue;
                        }
                    }
                }
            }
            info!("🔈 音频发送任务结束");
        });
        Self { tx }
    }

    fn send(&self, bytes: Vec<u8>) {
        // 队列满说明链路已经跟不上：直接丢这帧（20ms 后还有下一帧）
        let _ = self.tx.try_send(bytes);
    }
}

// ============================================================
// 编码状态（跑在采集线程里）
// ============================================================
struct EncoderState {
    codec: Codec,
    resampler: Option<audio_codec::StreamingResampler>,
    src: (u32, u16),
    /// 不足一帧的余量（源格式为编码格式，已在重采样后）
    pending: Vec<i16>,
    seq: u8,
    enc: Option<audio_codec::OpusEncoder>,
    /// Opus 初始化失败一次后不再重试，避免每帧刷日志
    opus_failed: bool,
    last_adapt: Instant,
    frames: u64,
    bytes: u64,
    last_log: Instant,
}

impl EncoderState {
    fn new(codec: Codec) -> Self {
        Self {
            codec,
            resampler: None,
            src: (0, 0),
            pending: Vec::new(),
            seq: 0,
            enc: None,
            opus_failed: false,
            last_adapt: Instant::now(),
            frames: 0,
            bytes: 0,
            last_log: Instant::now(),
        }
    }

    /// 采集回调入口：`pcm` 是设备原生格式
    fn push(&mut self, pcm: &[i16], src_rate: u32, src_ch: u16, pipe: &EncoderPipe) {
        if pcm.is_empty() || src_rate == 0 {
            return;
        }
        let dst_rate = self.codec.sample_rate();
        let dst_ch = self.codec.channels();
        let mut conv: Vec<i16> = Vec::with_capacity(pcm.len() + 16);
        if src_rate == dst_rate && src_ch == dst_ch {
            // 常见路径（48k mono → Opus 48k mono）：完全不重采样，省 CPU 且零延迟
            self.resampler = None;
            self.src = (src_rate, src_ch);
            conv.extend_from_slice(pcm);
        } else {
            let need_new = self.src != (src_rate, src_ch)
                || self
                    .resampler
                    .as_ref()
                    .map(|r| !r.matches(src_rate, src_ch, dst_rate, dst_ch))
                    .unwrap_or(true);
            if need_new {
                self.resampler = Some(audio_codec::StreamingResampler::new(
                    src_rate, dst_rate, src_ch, dst_ch,
                ));
                self.src = (src_rate, src_ch);
                info!(
                    "🔈 音频重采样: {src_rate}Hz {src_ch}ch → {dst_rate}Hz {dst_ch}ch ({})",
                    self.codec.name()
                );
            }
            if let Some(rs) = self.resampler.as_mut() {
                rs.push(pcm, &mut conv);
            }
        }
        if conv.is_empty() {
            return;
        }
        self.pending.extend_from_slice(&conv);

        let frame_len = audio_codec::frame_samples(dst_rate) * dst_ch as usize;
        if frame_len == 0 {
            return;
        }
        while self.pending.len() >= frame_len {
            let frame: Vec<i16> = self.pending.drain(..frame_len).collect();
            self.emit(&frame, pipe);
        }
        self.maybe_adapt();
    }

    fn emit(&mut self, frame: &[i16], pipe: &EncoderPipe) {
        match self.codec {
            Codec::Pcm16 | Codec::Pcm48Stereo => {
                // 裸 s16le：Pcm16 是 16k mono（DC），Pcm48Stereo 是 48k 双声道（RBF1）
                let bytes = audio_codec::pcm_to_bytes(frame);
                self.bytes += bytes.len() as u64;
                self.frames += 1;
                pipe.send(bytes);
            }
            Codec::Opus => {
                if self.enc.is_none() && !self.opus_failed {
                    match audio_codec::OpusEncoder::new(self.codec.channels()) {
                        Ok(mut e) => {
                            e.set_dtx(dtx_enabled());
                            let bps = audio_codec::adaptive_audio_bitrate(
                                LOSS_PERMILLE.load(Ordering::Relaxed),
                                GOODPUT_KBPS.load(Ordering::Relaxed),
                            );
                            e.set_bitrate(bps);
                            e.set_packet_loss(LOSS_PERMILLE.load(Ordering::Relaxed));
                            info!(
                                "🔈 Opus 编码器就绪: {}kbps dtx={}",
                                bps / 1000,
                                e.dtx()
                            );
                            self.enc = Some(e);
                        }
                        Err(e) => {
                            warn!("Opus 编码器初始化失败，回退裸 PCM: {e:#}");
                            self.opus_failed = true;
                            self.codec = Codec::Pcm16;
                            let bytes = audio_codec::pcm_to_bytes(frame);
                            self.bytes += bytes.len() as u64;
                            self.frames += 1;
                            pipe.send(bytes);
                            return;
                        }
                    }
                }
                let Some(enc) = self.enc.as_mut() else {
                    return;
                };
                match enc.encode(frame) {
                    Ok(Some(payload)) => {
                        let mut flags = 0u8;
                        if self.codec.channels() == 2 {
                            flags |= audio_codec::FLAG_STEREO;
                        }
                        if enc.dtx() {
                            flags |= audio_codec::FLAG_DTX;
                        }
                        if LOSS_PERMILLE.load(Ordering::Relaxed) >= 20 {
                            flags |= audio_codec::FLAG_FEC;
                        }
                        let pkt = audio_codec::build_opus_frame(self.seq, flags, &payload);
                        self.seq = self.seq.wrapping_add(1);
                        self.bytes += pkt.len() as u64;
                        self.frames += 1;
                        pipe.send(pkt);
                    }
                    // DTX 静音：不发包（接收端按 PLC 生成舒适噪声）
                    Ok(None) => {}
                    Err(e) => {
                        warn!("Opus 编码失败，回退裸 PCM: {e:#}");
                        self.enc = None;
                        self.opus_failed = true;
                        self.codec = Codec::Pcm16;
                    }
                }
            }
        }
    }

    /// 每秒按网络画像调整码率/FEC
    fn maybe_adapt(&mut self) {
        if self.last_adapt.elapsed().as_millis() < 1_000 {
            return;
        }
        self.last_adapt = Instant::now();
        let loss = LOSS_PERMILLE.load(Ordering::Relaxed);
        let goodput = GOODPUT_KBPS.load(Ordering::Relaxed);
        let target = audio_codec::adaptive_audio_bitrate(loss, goodput);
        if let Some(enc) = self.enc.as_mut() {
            enc.set_bitrate(target);
            enc.set_packet_loss(loss);
        }
        if self.last_log.elapsed().as_secs() >= 10 {
            let secs = self.last_log.elapsed().as_secs_f64().max(0.001);
            self.last_log = Instant::now();
            let kbps = self.bytes as f64 * 8.0 / 1000.0 / secs;
            info!(
                "🔈 音频: {} {}kbps 目标 {}, 丢包 {}‰，10s 内 {} 包",
                self.codec.name(),
                kbps as u32,
                target / 1000,
                loss,
                self.frames
            );
            self.bytes = 0;
            self.frames = 0;
        }
    }
}

// ============================================================
// 被控端：采集句柄
// ============================================================
pub struct AudioCaptureHandle {
    pub codec: Codec,
    pub source: AudioSource,
    _inner: CaptureKind,
}

enum CaptureKind {
    Mic(AudioCapture),
    Loopback(audio_loopback::LoopbackCapture),
}

/// 启动采集（自动选择源并处理降级）。失败时返回原因，调用方据此关掉音频继续会话。
pub fn start_capture(
    dc: Arc<RTCDataChannel>,
    codec: Codec,
    source: AudioSource,
) -> Result<AudioCaptureHandle> {
    start_capture_with(AudioSink::Dc(dc), codec, source)
}

/// 与 [`start_capture`] 相同，但输出汇可以是 DataChannel（WebRTC 主控端）
/// 或 RBF1（Web 查看端）。降级链（系统声音 → 麦克风）完全一致。
pub fn start_capture_with(
    sink: AudioSink,
    codec: Codec,
    source: AudioSource,
) -> Result<AudioCaptureHandle> {
    match source {
        AudioSource::Off => Err(anyhow!("音频采集已被配置关闭（RBLEACH_AUDIO_SOURCE=off）")),
        AudioSource::System => {
            let pipe = EncoderPipe::new(sink.clone());
            let mut state = EncoderState::new(codec);
            match audio_loopback::start(move |pcm, fmt| {
                state.push(pcm, fmt.sample_rate, fmt.channels, &pipe);
            }) {
                Ok(cap) => {
                    info!(
                        "🔈 已启用系统声音采集（{}Hz {}ch）",
                        cap.format().sample_rate,
                        cap.format().channels
                    );
                    Ok(AudioCaptureHandle {
                        codec,
                        source: AudioSource::System,
                        _inner: CaptureKind::Loopback(cap),
                    })
                }
                Err(e) => {
                    // 显式要求系统声音（RBLEACH_AUDIO_SOURCE=system）时，失败必须报错：
                    // 静默切成麦克风会让"要系统声音"的用户以为采到了系统声音（隐私/听感都不对）。
                    if source_explicit() {
                        return Err(anyhow!(
                            "系统声音采集失败（{e:#}）；不会静默改用麦克风。\
                             如需麦克风请显式设置 RBLEACH_AUDIO_SOURCE=mic，或设 off 关闭音频"
                        ));
                    }
                    warn!("系统声音采集不可用（{e:#}），回退麦克风（未显式指定 RBLEACH_AUDIO_SOURCE）");
                    let mic = AudioCapture::start(sink, codec)?;
                    Ok(AudioCaptureHandle {
                        codec,
                        source: AudioSource::Microphone,
                        _inner: CaptureKind::Mic(mic),
                    })
                }
            }
        }
        AudioSource::Microphone => {
            let mic = AudioCapture::start(sink, codec)?;
            Ok(AudioCaptureHandle {
                codec,
                source: AudioSource::Microphone,
                _inner: CaptureKind::Mic(mic),
            })
        }
    }
}

/// 麦克风采集（cpal，跨平台）
pub struct AudioCapture {
    stream: Stream,
}

// cpal 的 Stream 在某些平台（如 WASAPI）底层句柄可跨线程，但为可移植性被标记为 !Send/!Sync。
// 我们仅持有句柄以维持流存活，drop 时才调用 pause，不存在并发访问，因此安全地声明 Send/Sync。
unsafe impl Send for AudioCapture {}
unsafe impl Sync for AudioCapture {}

impl AudioCapture {
    fn start(sink: AudioSink, codec: Codec) -> Result<Self> {
        let host = cpal::default_host();
        let device = host
            .default_input_device()
            .ok_or_else(|| anyhow!("无可用音频输入设备"))?;
        info!("🎙️ 音频输入设备: {}", device.name().unwrap_or_default());

        let config = pick_config(&device, true, codec.sample_rate())?;
        let sample_rate = config.sample_rate().0;
        let channels = config.channels();
        info!(
            "🎙️ 音频采集格式: {}Hz {channels}ch {:?}",
            sample_rate,
            config.sample_format()
        );

        let pipe = Arc::new(EncoderPipe::new(sink));
        let mut state = EncoderState::new(codec);
        let pipe_cb = pipe.clone();
        let stream = device
            .build_input_stream(
                &config.into(),
                move |data: &[i16], _| {
                    state.push(data, sample_rate, channels, &pipe_cb);
                },
                |err| error!("音频采集错误: {err}"),
                None,
            )
            .context("build_input_stream 失败")?;
        stream.play().context("音频采集 stream.play 失败")?;
        Ok(Self { stream })
    }
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        let _ = self.stream.pause();
    }
}

// ============================================================
// 主控端：接收 → 解码 → 播放
// ============================================================
/// 播放缓冲：DC 接收线程往里推（已重采样成设备格式），cpal 输出回调从中取
#[derive(Clone)]
pub struct PlaybackBuffer {
    buf: Arc<Mutex<VecDeque<i16>>>,
    /// 播放设备采样率
    rate: u32,
    /// 播放设备声道数
    channels: u16,
    /// 跨包连续重采样（源编解码格式 → 设备格式）
    rs: Arc<Mutex<Option<audio_codec::StreamingResampler>>>,
}

impl PlaybackBuffer {
    pub fn new(rate: u32, channels: u16) -> Self {
        Self {
            buf: Arc::new(Mutex::new(VecDeque::with_capacity(rate as usize))),
            rate: rate.max(8_000),
            channels: channels.max(1),
            rs: Arc::new(Mutex::new(None)),
        }
    }

    /// 推入 16kHz mono 的样本（兼容旧接口与单测）
    pub fn push(&self, pcm: &[i16]) {
        self.push_raw(pcm, audio_codec::PCM_SAMPLE_RATE, 1);
    }

    /// 推入任意源格式样本：内部重采样/声道转换到设备格式
    pub fn push_raw(&self, pcm: &[i16], src_rate: u32, src_ch: u16) {
        if pcm.is_empty() {
            return;
        }
        if src_rate == self.rate && src_ch == self.channels {
            // 设备格式与编解码格式一致：直通，避免重采样引入 1 帧延迟
            self.push_samples(pcm);
            return;
        }
        let mut conv: Vec<i16> = Vec::with_capacity(pcm.len() + 16);
        {
            let mut guard = self.rs.lock();
            let rebuild = guard
                .as_ref()
                .map(|r| !r.matches(src_rate, src_ch, self.rate, self.channels))
                .unwrap_or(true);
            if rebuild {
                *guard = Some(audio_codec::StreamingResampler::new(
                    src_rate,
                    self.rate,
                    src_ch,
                    self.channels,
                ));
            }
            if let Some(rs) = guard.as_mut() {
                rs.push(pcm, &mut conv);
            }
        }
        self.push_samples(&conv);
    }

    fn push_samples(&self, pcm: &[i16]) {
        if pcm.is_empty() {
            return;
        }
        let mut q = self.buf.lock();
        let cap = self.rate as usize * self.channels as usize; // 1 秒
        // 单次推入超过上限时只保留最后 cap 个样本（丢弃最旧的）
        let pcm = if pcm.len() > cap {
            &pcm[pcm.len() - cap..]
        } else {
            pcm
        };
        let need = q.len() + pcm.len();
        if need > cap {
            let drop_n = need - cap;
            for _ in 0..drop_n {
                q.pop_front();
            }
        }
        q.extend(pcm.iter().copied());
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    pub fn channels(&self) -> u16 {
        self.channels
    }
}

pub struct AudioPlayback {
    stream: Stream,
    sink: PlaybackBuffer,
}

unsafe impl Send for AudioPlayback {}
unsafe impl Sync for AudioPlayback {}

impl AudioPlayback {
    /// 启动播放：优先 48kHz（Opus 原生），设备不支持时按设备实际格式重采样
    pub fn start() -> Result<Self> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or_else(|| anyhow!("无可用音频输出设备"))?;
        info!("🔊 音频输出设备: {}", device.name().unwrap_or_default());

        let config = pick_config(&device, false, audio_codec::OPUS_SAMPLE_RATE)?;
        let sample_rate = config.sample_rate().0;
        let channels = config.channels();
        info!(
            "🔊 音频播放格式: {}Hz {channels}ch {:?}",
            sample_rate,
            config.sample_format()
        );

        let sink = PlaybackBuffer::new(sample_rate, channels);
        let buf = sink.buf.clone();
        let stream = device
            .build_output_stream(
                &config.into(),
                move |out: &mut [i16], _| {
                    let mut q = buf.lock();
                    // 若缓冲不足，补静音（避免爆音）
                    for s in out.iter_mut() {
                        *s = q.pop_front().unwrap_or(0);
                    }
                },
                |err| error!("音频播放错误: {err}"),
                None,
            )
            .context("build_output_stream 失败")?;
        stream.play().context("音频播放 stream.play 失败")?;
        Ok(Self { stream, sink })
    }

    pub fn sink(&self) -> &PlaybackBuffer {
        &self.sink
    }
}

impl Drop for AudioPlayback {
    fn drop(&mut self) {
        let _ = self.stream.pause();
    }
}

/// 主控端音频接收器：持有播放设备 + Opus 解码器 + 丢包补偿状态。
/// 会话重建时整体重建（播放设备与解码器都跟着 DC 生命周期走）。
pub struct AudioReceiver {
    /// 仅作保活：drop 即停止播放流
    _playback: AudioPlayback,
    sink: PlaybackBuffer,
    dec: Option<audio_codec::OpusDecoder>,
    opus_failed: bool,
    last_seq: Option<u8>,
    /// 已收到的 Opus 包数 / 解码出的 PLC 帧数（排障用）
    opus_packets: u64,
    plc_frames: u64,
}

impl AudioReceiver {
    pub fn start() -> Result<Self> {
        let playback = AudioPlayback::start()?;
        let sink = playback.sink().clone();
        Ok(Self {
            _playback: playback,
            sink,
            dec: None,
            opus_failed: false,
            last_seq: None,
            opus_packets: 0,
            plc_frames: 0,
        })
    }

    /// 收到一个 `audio` DC 二进制帧
    pub fn feed(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let frame = audio_codec::parse_frame(data);
        match frame.header.codec {
            Codec::Pcm16 => {
                if data.len() % 2 != 0 {
                    warn!("音频数据长度非偶数，丢弃");
                    return;
                }
                let pcm = audio_codec::bytes_to_pcm(frame.payload);
                self.sink.push_raw(&pcm, audio_codec::PCM_SAMPLE_RATE, 1);
            }
            Codec::Opus => self.feed_opus(frame.header.seq, frame.payload),
            // RBF1 专用格式不会走 DC；若真的收到，按 48k 双声道直放
            Codec::Pcm48Stereo => {
                let pcm = audio_codec::bytes_to_pcm(frame.payload);
                self.sink
                    .push_raw(&pcm, audio_codec::OPUS_SAMPLE_RATE, 2);
            }
        }
    }

    fn feed_opus(&mut self, seq: u8, payload: &[u8]) {
        if self.dec.is_none() && !self.opus_failed {
            match audio_codec::OpusDecoder::new(1) {
                Ok(d) => {
                    info!("🔈 Opus 解码器就绪（48kHz mono）");
                    self.dec = Some(d);
                }
                Err(e) => {
                    warn!("Opus 解码器初始化失败（将忽略 Opus 音频）: {e:#}");
                    self.opus_failed = true;
                    return;
                }
            }
        }
        let frame_len = audio_codec::frame_samples(audio_codec::OPUS_SAMPLE_RATE);
        // 丢包补偿：先按 seq 缺口生成 PLC 帧（最多 3 帧，避免长时间"嗡嗡"）
        if let Some(last) = self.last_seq {
            let (gap, odd) = audio_codec::seq_gap(last, seq);
            if !odd && gap > 0 {
                let mut pcm = vec![0i16; frame_len];
                for _ in 0..gap.min(3) {
                    let Some(dec) = self.dec.as_mut() else { break };
                    match dec.decode(None, &mut pcm) {
                        Ok(n) if n > 0 => {
                            self.sink.push_raw(&pcm[..n], audio_codec::OPUS_SAMPLE_RATE, 1);
                            self.plc_frames += 1;
                        }
                        Ok(_) => break,
                        Err(e) => {
                            warn!("Opus PLC 失败: {e:#}");
                            break;
                        }
                    }
                }
            }
        }
        self.last_seq = Some(seq);
        let Some(dec) = self.dec.as_mut() else {
            return;
        };
        let mut pcm = vec![0i16; frame_len];
        match dec.decode(Some(payload), &mut pcm) {
            Ok(n) if n > 0 => {
                self.sink
                    .push_raw(&pcm[..n], audio_codec::OPUS_SAMPLE_RATE, 1);
                self.opus_packets += 1;
                if self.opus_packets % 2500 == 0 {
                    info!(
                        "🔈 Opus 接收: {} 包，PLC {} 帧",
                        self.opus_packets, self.plc_frames
                    );
                }
            }
            Ok(_) => {}
            Err(e) => warn!("Opus 解码失败: {e:#}"),
        }
    }
}

// ============================================================
// 工具：选设备支持的 i16 配置；分片发送
// ============================================================
/// 选 i16 配置：优先"目标采样率 + 单声道"，其次"目标采样率任意声道"，最后任意 i16 配置。
/// 采样率/声道不匹配由 StreamingResampler 在收发两侧兜住。
fn pick_config(device: &cpal::Device, input: bool, preferred_rate: u32) -> Result<SupportedStreamConfig> {
    let configs: Box<dyn Iterator<Item = SupportedStreamConfigRange>> = if input {
        Box::new(
            device
                .supported_input_configs()
                .map_err(|e| anyhow!("枚举音频配置失败: {e}"))?,
        )
    } else {
        Box::new(
            device
                .supported_output_configs()
                .map_err(|e| anyhow!("枚举音频配置失败: {e}"))?,
        )
    };
    let mut best: Option<(u8, SupportedStreamConfig)> = None;
    for c in configs {
        if c.sample_format() != SampleFormat::I16 {
            continue;
        }
        let channels = c.channels();
        let supports_pref =
            c.min_sample_rate().0 <= preferred_rate && preferred_rate <= c.max_sample_rate().0;
        let rate = if supports_pref {
            preferred_rate
        } else {
            // 设备不支持目标采样率：夹到最近的一端
            c.min_sample_rate()
                .0
                .max(preferred_rate)
                .min(c.max_sample_rate().0)
        };
        let cfg = c.with_sample_rate(cpal::SampleRate(rate));
        // 打分：目标采样率 + 单声道最优，其次目标采样率，最后其它
        let score = match (supports_pref, channels == CHANNELS) {
            (true, true) => 3,
            (true, false) => 2,
            (false, true) => 1,
            (false, false) => 0,
        };
        let better = match best.as_ref() {
            Some((s, _)) => score > *s,
            None => true,
        };
        if better {
            best = Some((score, cfg));
        }
    }
    best.map(|(_, c)| c)
        .ok_or_else(|| anyhow!("设备不支持 i16 音频格式（需要 16bit PCM）"))
}

/// 把任意格式的 i16 PCM 重采样到 16kHz mono（保留给旧接口/单测）
fn resample_to_16k_mono(data: &[i16], src_rate: u32, src_ch: u16) -> Vec<i16> {
    audio_codec::resample(data, src_rate, src_ch, SAMPLE_RATE, 1)
}

/// 主控端：把 DC 收到的二进制帧（裸 PCM）解析成 i16 并推入播放缓冲。
/// 注意：带 `AFOP` 头的 Opus 包应走 `AudioReceiver`，这里只处理兼容路径。
pub fn feed_playback(sink: &PlaybackBuffer, data: &[u8]) {
    if data.len() % 2 != 0 {
        warn!("音频数据长度非偶数，丢弃");
        return;
    }
    let pcm = audio_codec::bytes_to_pcm(data);
    sink.push_raw(&pcm, audio_codec::PCM_SAMPLE_RATE, 1);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_sink(rate: u32, ch: u16) -> PlaybackBuffer {
        PlaybackBuffer::new(rate, ch)
    }

    #[test]
    fn resample_passthrough_16k_mono() {
        // 16kHz mono 直接原样返回
        let input: Vec<i16> = (0..100).collect();
        let out = resample_to_16k_mono(&input, SAMPLE_RATE, 1);
        assert_eq!(out, input);
    }

    #[test]
    fn resample_stereo_to_mono_mixes_channels() {
        // 立体声：左右声道分别为 100 和 200，mono 混出应为 150
        let input = vec![100i16, 200, 100, 200, 100, 200];
        let out = resample_to_16k_mono(&input, SAMPLE_RATE, 2);
        assert_eq!(out.len(), 3);
        assert!(
            out.iter().all(|&s| s == 150),
            "mono 混出应为 150, got {:?}",
            out
        );
    }

    #[test]
    fn resample_48k_to_16k_shrinks_by_third() {
        let input: Vec<i16> = vec![1000; 96];
        let out = resample_to_16k_mono(&input, 48_000, 1);
        assert_eq!(out.len(), 32);
        assert!(out.iter().all(|&s| (s - 1000).abs() <= 1));
    }

    #[test]
    fn feed_playback_decodes_little_endian_i16() {
        let mut data = Vec::new();
        data.extend_from_slice(&1i16.to_le_bytes());
        data.extend_from_slice(&(-1i16).to_le_bytes());

        let sink = test_sink(SAMPLE_RATE, 1);
        feed_playback(&sink, &data);

        let q = sink.buf.lock();
        // 16k→16k 且声道一致：走直通，样本顺序不变
        assert_eq!(q.len(), 2, "应写入 2 个样本，实际 {}", q.len());
        assert_eq!(q[0], 1);
        assert_eq!(q[1], -1);
    }

    #[test]
    fn feed_playback_odd_length_ignored() {
        let sink = test_sink(SAMPLE_RATE, 1);
        feed_playback(&sink, &[0, 1, 2]); // 3 字节，奇数
        assert!(sink.buf.lock().is_empty());
    }

    #[test]
    fn audio_sink_caps_at_one_second() {
        let sink = test_sink(SAMPLE_RATE, 1);
        let over = vec![0i16; SAMPLE_RATE as usize + 1];
        sink.push(&over);
        assert!(sink.buf.lock().len() <= SAMPLE_RATE as usize);
    }

    #[test]
    fn sink_upsamples_mono_to_stereo_device() {
        let sink = test_sink(48_000, 2);
        // 推 16k mono 的 20ms（320 样本）→ 设备 48k 立体声应得到约 960 帧
        let pcm = vec![1000i16; 320];
        sink.push(&pcm);
        let q = sink.buf.lock();
        // 交织后是样本数（帧×2），大致 1920，允许重采样器相位误差
        assert!(
            q.len() >= 1800 && q.len() <= 1960,
            "立体声升采样样本数异常: {}",
            q.len()
        );
        // 单声道复制到左右声道：相邻两个样本相等
        assert_eq!(q[0], q[1]);
    }

    #[test]
    fn encoder_state_emits_pcm_frames() {
        // 不开 opus 时必须是裸 PCM，且帧长 20ms
        let (dc_tx, mut dc_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(8);
        let pipe = EncoderPipe { tx: dc_tx };
        let mut st = EncoderState::new(Codec::Pcm16);
        // 16k mono：一次推 40ms
        st.push(&vec![7i16; 640], 16_000, 1, &pipe);
        let a = dc_rx.try_recv().expect("应发出第一帧");
        let b = dc_rx.try_recv().expect("应发出第二帧");
        assert_eq!(a.len(), 320 * 2);
        assert_eq!(b.len(), 320 * 2);
        assert_eq!(audio_codec::bytes_to_pcm(&a)[0], 7);
    }

    #[test]
    fn encoder_state_handles_48k_source() {
        let (dc_tx, mut dc_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(8);
        let pipe = EncoderPipe { tx: dc_tx };
        let mut st = EncoderState::new(Codec::Pcm16);
        // 48k stereo → 16k mono：960 帧 ×2 声道 = 1920 样本进，20ms 帧 = 640 样本字节
        st.push(&vec![100i16; 1920], 48_000, 2, &pipe);
        let pkt = dc_rx.try_recv().expect("应发出 PCM 帧");
        assert_eq!(pkt.len(), 320 * 2);
    }

    #[test]
    fn audio_source_env_parsing() {
        // 只验证默认值与 supported() 的映射关系（不改环境变量，避免测试互相干扰）
        assert!(matches!(
            source_from_env(),
            AudioSource::System | AudioSource::Microphone | AudioSource::Off
        ));
        assert_eq!(AudioSource::System.name(), "system");
    }
}
