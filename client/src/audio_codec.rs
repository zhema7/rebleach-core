// 音频编解码与线上帧格式（平台中立，可在 Linux 上 `cargo test --no-default-features` 单测）
//
// 兼容策略（不改任何信令/控制协议字段）：
// - 旧对端（0.4.x 及更早）：`audio` DataChannel 上是裸小端 i16 PCM（16kHz mono，见 `PCM_SAMPLE_RATE`）。
// - 新对端：双方在 `Hello.caps` 里都声明 `audio-opus` 后，改发带 8 字节头的 Opus 包。
// - **收侧不依赖协商结果**：带 `AFOP` 魔数即按 Opus 解析，否则按裸 PCM 解析。这样
//   "新主控端 + 旧被控端"（旧端忽略 caps，继续发 PCM）也不会把 PCM 当 Opus 解码。
//
// 帧格式（Opus 包，`audio` DC 二进制帧）：
//   0..4   b"AFOP"      魔数（4 字节 i16 小端样本同时命中此值的概率可忽略）
//   4      version      目前恒为 1
//   5      seq          包序号（u8 回绕），用于丢包检测与 PLC
//   6      flags        bit0=stereo bit1=dtx bit2=inband-fec-requested
//   7      reserved     预留（必须为 0）
//   8..    payload      Opus 码流（DTX 静音包可为空，通常直接不发）
//
// 选 8 字节头而不是把所有信息塞协议字段，是为了满足"协议字段尽量不改"：
// 音频通道本来就是二进制帧，加自带描述头对旧端安全（旧端只写不读该通道）。
use anyhow::{Result, anyhow};

/// Opus 包魔数
pub const OPUS_MAGIC: [u8; 4] = *b"AFOP";
pub const OPUS_VERSION: u8 = 1;
pub const OPUS_HEADER_LEN: usize = 8;

/// Opus 原生采样率（libopus 只支持 8/12/16/24/48kHz，48k 音质最好）
pub const OPUS_SAMPLE_RATE: u32 = 48_000;
/// 兼容旧对端的裸 PCM 采样率
pub const PCM_SAMPLE_RATE: u32 = 16_000;
/// 音频帧长（ms）：20ms 是 Opus/WebRTC 的通用折中（延迟 vs 开销）
pub const FRAME_MS: u32 = 20;

/// flags 位定义
pub const FLAG_STEREO: u8 = 0x01;
pub const FLAG_DTX: u8 = 0x02;
pub const FLAG_FEC: u8 = 0x04;

/// 单帧每声道样本数（20ms）
pub fn frame_samples(sample_rate: u32) -> usize {
    (sample_rate as usize * FRAME_MS as usize) / 1000
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    /// 裸小端 i16 PCM（旧对端 / 未启用 Opus 的构建）
    Pcm16,
    /// Opus（带 AFOP 头）
    Opus,
    /// RBF1（Web 查看端）：48kHz 双声道 s16le 裸 PCM，20ms 一帧（3840 字节）
    ///
    /// 只用于 WebViewer 的 WS 推流，不进 DataChannel，也不参与能力协商。
    Pcm48Stereo,
}

impl Codec {
    pub fn sample_rate(self) -> u32 {
        match self {
            Codec::Opus => OPUS_SAMPLE_RATE,
            Codec::Pcm16 => PCM_SAMPLE_RATE,
            Codec::Pcm48Stereo => OPUS_SAMPLE_RATE,
        }
    }

    pub fn channels(self) -> u16 {
        // DC 链路固定单声道（系统声音做远程听感足够，且省一半码率）；
        // RBF1 按服务端契约 §6 走双声道。
        match self {
            Codec::Pcm48Stereo => 2,
            _ => 1,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Codec::Opus => "opus",
            Codec::Pcm16 => "pcm16",
            Codec::Pcm48Stereo => "pcm48-stereo",
        }
    }
}

/// 本构建是否真的编进了 Opus（`--features opus` 且链接到 libopus）
pub fn opus_compiled() -> bool {
    cfg!(feature = "opus")
}

/// 能力协商：只有双方都支持才用 Opus，否则保持裸 PCM（旧端零感知）
pub fn choose_codec(local_supports_opus: bool, peer_supports_opus: bool) -> Codec {
    if local_supports_opus && peer_supports_opus {
        Codec::Opus
    } else {
        Codec::Pcm16
    }
}

/// 解析后的音频帧
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    pub codec: Codec,
    pub seq: u8,
    pub flags: u8,
}

#[derive(Debug, Clone, Copy)]
pub struct AudioFrame<'a> {
    pub header: FrameHeader,
    pub payload: &'a [u8],
}

/// 解析一个 `audio` DC 二进制帧。
///
/// 判据只有"足够长 + 魔数 + 版本号"：不满足就一律按裸 PCM 处理，
/// 这样旧被控端（永远不带头）与未来版本（版本号不同）都能安全退化。
pub fn parse_frame(data: &[u8]) -> AudioFrame<'_> {
    let is_opus = data.len() > OPUS_HEADER_LEN
        && data[..4] == OPUS_MAGIC
        && data[4] == OPUS_VERSION;
    if is_opus {
        AudioFrame {
            header: FrameHeader {
                codec: Codec::Opus,
                seq: data[5],
                flags: data[6],
            },
            payload: &data[OPUS_HEADER_LEN..],
        }
    } else {
        AudioFrame {
            header: FrameHeader {
                codec: Codec::Pcm16,
                seq: 0,
                flags: 0,
            },
            payload: data,
        }
    }
}

/// 组一个 Opus 包（含 8 字节头）
pub fn build_opus_frame(seq: u8, flags: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(OPUS_HEADER_LEN + payload.len());
    out.extend_from_slice(&OPUS_MAGIC);
    out.push(OPUS_VERSION);
    out.push(seq);
    out.push(flags);
    out.push(0);
    out.extend_from_slice(payload);
    out
}

/// 把 i16 切片编码成小端字节（裸 PCM 帧）
pub fn pcm_to_bytes(pcm: &[i16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(pcm.len() * 2);
    for s in pcm {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

/// 把裸 PCM 字节解码成 i16（奇数字节丢弃末尾 1 字节）
pub fn bytes_to_pcm(data: &[u8]) -> Vec<i16> {
    data.chunks_exact(2)
        .map(|c| i16::from_le_bytes([c[0], c[1]]))
        .collect()
}

/// 丢包检测：从上一次收到的 seq 到本次 seq 之间缺了几包。
/// 返回 `(缺失包数, 是否疑似回绕/乱序)`；缺失包数上限由调用方限制（PLC 不宜过长）。
pub fn seq_gap(last: u8, cur: u8) -> (u8, bool) {
    let gap = cur.wrapping_sub(last).wrapping_sub(1);
    // 差值大于 128 视为乱序/回绕（而不是真丢了 200 个包）
    if gap > 128 { (0, true) } else { (gap, false) }
}

// ============================================================
// 重采样 / 声道转换
// ============================================================
/// 一次性重采样 + 声道转换（采集侧：设备格式 → 编解码格式）。
///
/// - 下混到 1 声道：各声道取平均
/// - 单声道升到多声道：复制
/// - 声道数相同：逐声道线性插值
pub fn resample(input: &[i16], src_rate: u32, src_ch: u16, dst_rate: u32, dst_ch: u16) -> Vec<i16> {
    let src_ch = src_ch.max(1) as usize;
    let dst_ch = dst_ch.max(1) as usize;
    if src_rate == 0 || dst_rate == 0 || input.is_empty() {
        return Vec::new();
    }
    let frames = input.len() / src_ch;
    if frames == 0 {
        return Vec::new();
    }
    let ratio = dst_rate as f64 / src_rate as f64;
    let out_frames = ((frames as f64) * ratio).round() as usize;
    let mut out = Vec::with_capacity(out_frames * dst_ch);
    for i in 0..out_frames {
        let pos = i as f64 / ratio;
        let idx = pos.floor() as usize;
        let frac = pos - idx as f64;
        if dst_ch == 1 && src_ch > 1 {
            // 下混：两端各帧内取平均后插值
            let a = mean_frame(input, frames, src_ch, idx);
            let b = mean_frame(input, frames, src_ch, (idx + 1).min(frames - 1));
            out.push(mix_i16(a, b, frac));
        } else if src_ch == 1 {
            let a = input[idx.min(frames - 1)] as f64;
            let b = input[(idx + 1).min(frames - 1)] as f64;
            let v = (a + (b - a) * frac) as i16;
            for _ in 0..dst_ch {
                out.push(v);
            }
        } else {
            for c in 0..dst_ch {
                let sc = c.min(src_ch - 1);
                let a = input[idx * src_ch + sc] as f64;
                let b = input[(idx + 1).min(frames - 1) * src_ch + sc] as f64;
                out.push((a + (b - a) * frac) as i16);
            }
        }
    }
    out
}

fn mean_frame(input: &[i16], frames: usize, ch: usize, idx: usize) -> f64 {
    let idx = idx.min(frames.saturating_sub(1));
    let base = idx * ch;
    let mut sum = 0i64;
    for c in 0..ch {
        sum += input[base + c] as i64;
    }
    sum as f64 / ch as f64
}

fn mix_i16(a: f64, b: f64, frac: f64) -> i16 {
    (a + (b - a) * frac) as i16
}

/// 流式重采样器：跨包保持相位连续（播放侧 48k → 设备采样率）。
///
/// 逐包独立线性插值会在包边界产生相位跳变（48k→44.1k 每 20ms 一次爆音），
/// 这里保留 2 帧历史 + 小数相位，保证输出连续。
pub struct StreamingResampler {
    src_rate: u32,
    dst_rate: u32,
    src_ch: usize,
    dst_ch: usize,
    /// 下一次输出样本在 "历史(2帧) + 本次输入" 坐标系中的位置
    pos: f64,
    hist: Vec<i16>,
    started: bool,
}

impl StreamingResampler {
    pub fn new(src_rate: u32, dst_rate: u32, src_ch: u16, dst_ch: u16) -> Self {
        let src_ch = src_ch.max(1) as usize;
        let dst_ch = dst_ch.max(1) as usize;
        Self {
            src_rate: src_rate.max(1),
            dst_rate: dst_rate.max(1),
            src_ch,
            dst_ch,
            pos: 0.0,
            hist: vec![0i16; src_ch * 2],
            started: false,
        }
    }

    /// 输入是否与当前重采样器一致（不一致应重建）
    pub fn matches(&self, src_rate: u32, src_ch: u16, dst_rate: u32, dst_ch: u16) -> bool {
        self.src_rate == src_rate
            && self.src_ch == src_ch as usize
            && self.dst_rate == dst_rate
            && self.dst_ch == dst_ch as usize
    }

    /// 推入一段源格式 PCM，把目标格式样本追加到 `out`
    pub fn push(&mut self, input: &[i16], out: &mut Vec<i16>) {
        let frames = input.len() / self.src_ch;
        if frames == 0 {
            return;
        }
        // 扩展序列：hist(2 帧) + 本次输入；长度 L = frames + 2
        let total = frames + 2;
        let ratio = self.src_rate as f64 / self.dst_rate as f64;
        // 首包从历史末尾（静音）开始，避免把第一帧拖后
        if !self.started {
            self.pos = 1.0;
            self.started = true;
        }
        loop {
            let i = self.pos.floor() as usize;
            if i + 1 >= total {
                break;
            }
            let frac = self.pos - i as f64;
            for c in 0..self.dst_ch {
                let a = self.sample_at(input, frames, i, c);
                let b = self.sample_at(input, frames, i + 1, c);
                out.push(mix_i16(a, b, frac));
            }
            self.pos += ratio;
        }
        // 平移坐标系：新 hist = 本次输入最后 2 帧
        self.pos -= (total - 2) as f64;
        if self.pos < 0.0 {
            self.pos = 0.0;
        }
        for k in 0..2 {
            let src_frame = frames.saturating_sub(2) + k;
            for c in 0..self.src_ch {
                let v = if frames == 0 {
                    0
                } else if src_frame < frames {
                    input[src_frame * self.src_ch + c]
                } else {
                    0
                };
                self.hist[k * self.src_ch + c] = v;
            }
        }
    }

    /// 取 "历史(2) + 当前输入" 坐标下的第 idx 帧、第 dst 声道的值
    fn sample_at(&self, input: &[i16], frames: usize, idx: usize, dst_c: usize) -> f64 {
        let src_c = if self.dst_ch == 1 && self.src_ch > 1 {
            None
        } else if self.src_ch == 1 {
            Some(0)
        } else {
            Some(dst_c.min(self.src_ch - 1))
        };
        let get = |frame: usize| -> f64 {
            let (base, ch) = if frame < 2 {
                (frame * self.src_ch, self.src_ch)
            } else {
                let f = (frame - 2).min(frames.saturating_sub(1));
                (f * self.src_ch, self.src_ch)
            };
            let _ = ch;
            match src_c {
                Some(c) => {
                    if frame < 2 {
                        self.hist[base + c] as f64
                    } else {
                        input[base + c] as f64
                    }
                }
                None => {
                    // 下混：帧内各声道平均
                    let mut sum = 0i64;
                    for c in 0..self.src_ch {
                        sum += if frame < 2 {
                            self.hist[base + c] as i64
                        } else {
                            input[base + c] as i64
                        };
                    }
                    sum as f64 / self.src_ch as f64
                }
            }
        };
        get(idx)
    }
}

// ============================================================
// Opus 编解码（feature = "opus"）
//
// 直接用 libopus 的 C ABI 而不是引第三方 crate：
// 1) 不新增 Cargo.lock 条目（本仓库的 lock 无法在此环境重新生成）；
// 2) 只需要 libopus 的导入库/DLL，不引入 cmake 构建链；
// 3) DTX / 带内 FEC / 丢失率 / 码率都能通过 encoder_ctl 精确控制。
//
// 启用方式见 README/报告：`--features opus`，并保证链接期能解析 `opus`。
// 未启用时 `OpusEncoder::new` 返回明确错误，上层自动回退 PCM。
// ============================================================
#[cfg(feature = "opus")]
mod opus_ffi {
    use std::os::raw::{c_char, c_int};

    #[repr(C)]
    pub struct OpusEncoder {
        _private: [u8; 0],
    }
    #[repr(C)]
    pub struct OpusDecoder {
        _private: [u8; 0],
    }

    // libopus 的请求码（opus_defines.h）
    pub const OPUS_SET_BITRATE_REQUEST: c_int = 4002;
    pub const OPUS_SET_COMPLEXITY_REQUEST: c_int = 4010;
    pub const OPUS_SET_INBAND_FEC_REQUEST: c_int = 4012;
    pub const OPUS_SET_PACKET_LOSS_PERC_REQUEST: c_int = 4014;
    pub const OPUS_SET_DTX_REQUEST: c_int = 4016;
    pub const OPUS_SET_SIGNAL_REQUEST: c_int = 4024;
    /// OPUS_SIGNAL_VOICE
    pub const OPUS_SIGNAL_VOICE: c_int = 3001;
    /// OPUS_APPLICATION_VOIP
    pub const OPUS_APPLICATION_VOIP: c_int = 2048;

    // 链接期需要能解析到 libopus（Windows: opus.lib + opus.dll；Linux: -lopus）
    #[link(name = "opus")]
    unsafe extern "C" {
        pub fn opus_encoder_create(
            fs: c_int,
            channels: c_int,
            application: c_int,
            error: *mut c_int,
        ) -> *mut OpusEncoder;
        pub fn opus_encoder_destroy(st: *mut OpusEncoder);
        pub fn opus_encode(
            st: *mut OpusEncoder,
            pcm: *const i16,
            frame_size: c_int,
            data: *mut u8,
            max_data_bytes: c_int,
        ) -> c_int;
        pub fn opus_encoder_ctl(st: *mut OpusEncoder, request: c_int, ...) -> c_int;

        pub fn opus_decoder_create(
            fs: c_int,
            channels: c_int,
            error: *mut c_int,
        ) -> *mut OpusDecoder;
        pub fn opus_decoder_destroy(st: *mut OpusDecoder);
        pub fn opus_decode(
            st: *mut OpusDecoder,
            data: *const u8,
            len: c_int,
            pcm: *mut i16,
            frame_size: c_int,
            decode_fec: c_int,
        ) -> c_int;
        pub fn opus_strerror(error: c_int) -> *const c_char;
    }
}

#[cfg(feature = "opus")]
fn opus_err(code: i32) -> anyhow::Error {
    unsafe {
        let p = opus_ffi::opus_strerror(code);
        let msg = if p.is_null() {
            format!("opus 错误码 {code}")
        } else {
            std::ffi::CStr::from_ptr(p)
                .to_string_lossy()
                .into_owned()
        };
        anyhow!("{msg}（code={code}）")
    }
}

/// Opus 编码器。`Send` 由调用方保证单线程使用（libopus 的 encoder 非线程安全）。
#[cfg(feature = "opus")]
pub struct OpusEncoder {
    st: *mut opus_ffi::OpusEncoder,
    channels: u16,
    bitrate_bps: u32,
    loss_permille: u32,
    dtx: bool,
}

#[cfg(feature = "opus")]
unsafe impl Send for OpusEncoder {}

#[cfg(feature = "opus")]
impl OpusEncoder {
    pub fn new(channels: u16) -> Result<Self> {
        let mut err: i32 = 0;
        let st = unsafe {
            opus_ffi::opus_encoder_create(
                OPUS_SAMPLE_RATE as i32,
                channels as i32,
                opus_ffi::OPUS_APPLICATION_VOIP,
                &mut err,
            )
        };
        if st.is_null() || err != 0 {
            return Err(if err != 0 {
                opus_err(err)
            } else {
                anyhow!("opus_encoder_create 返回空指针")
            });
        }
        let mut me = Self {
            st,
            channels,
            bitrate_bps: 32_000,
            loss_permille: 0,
            dtx: false,
        };
        // 语音信号 + 中复杂度：远程系统声音以人声/音乐混合为主，VoIP 模式抗丢包更好
        unsafe {
            opus_ffi::opus_encoder_ctl(me.st, opus_ffi::OPUS_SET_SIGNAL_REQUEST, opus_ffi::OPUS_SIGNAL_VOICE);
            opus_ffi::opus_encoder_ctl(me.st, opus_ffi::OPUS_SET_COMPLEXITY_REQUEST, 5);
        }
        me.set_bitrate(32_000);
        Ok(me)
    }

    pub fn set_bitrate(&mut self, bps: u32) {
        // 6–64kbps：单声道语音合理区间，超出会被 libopus 静默钳制
        let bps = bps.clamp(6_000, 64_000);
        if bps == self.bitrate_bps {
            return;
        }
        unsafe {
            opus_ffi::opus_encoder_ctl(
                self.st,
                opus_ffi::OPUS_SET_BITRATE_REQUEST,
                bps as i32,
            );
        }
        self.bitrate_bps = bps;
    }

    pub fn bitrate(&self) -> u32 {
        self.bitrate_bps
    }

    /// 带内 FEC：丢包率越高，编码器会在当前包内嵌上一帧的低码率副本（接收端可恢复）
    pub fn set_packet_loss(&mut self, permille: u32) {
        let permille = permille.min(500);
        if permille == self.loss_permille {
            return;
        }
        unsafe {
            opus_ffi::opus_encoder_ctl(
                self.st,
                opus_ffi::OPUS_SET_PACKET_LOSS_PERC_REQUEST,
                permille as i32,
            );
            // 丢包率 >0 时才开 FEC，否则纯浪费码率
            opus_ffi::opus_encoder_ctl(
                self.st,
                opus_ffi::OPUS_SET_INBAND_FEC_REQUEST,
                if permille >= 20 { 1 } else { 0 },
            );
        }
        self.loss_permille = permille;
    }

    pub fn set_dtx(&mut self, on: bool) {
        if on == self.dtx {
            return;
        }
        unsafe {
            opus_ffi::opus_encoder_ctl(self.st, opus_ffi::OPUS_SET_DTX_REQUEST, if on { 1 } else { 0 });
        }
        self.dtx = on;
    }

    pub fn dtx(&self) -> bool {
        self.dtx
    }

    /// 编码一帧（`pcm` 每声道 `frame_samples(48000)` 个样本）。
    /// 返回 `None` 表示 DTX 静音（调用方不应发送空包，否则白白占带宽）。
    pub fn encode(&mut self, pcm: &[i16]) -> Result<Option<Vec<u8>>> {
        let want = frame_samples(OPUS_SAMPLE_RATE) * self.channels as usize;
        if pcm.len() < want {
            return Err(anyhow!(
                "opus 输入样本不足：{} < {}",
                pcm.len(),
                want
            ));
        }
        // 4000 字节足够 64kbps 的单声道包（1275 是协议上限，留余量）
        let mut out = vec![0u8; 1_500];
        let n = unsafe {
            opus_ffi::opus_encode(
                self.st,
                pcm.as_ptr(),
                frame_samples(OPUS_SAMPLE_RATE) as i32,
                out.as_mut_ptr(),
                out.len() as i32,
            )
        };
        if n < 0 {
            return Err(opus_err(n));
        }
        // DTX 时 libopus 返回 0 或 1 字节的"空包"
        if n <= 1 {
            return Ok(None);
        }
        out.truncate(n as usize);
        Ok(Some(out))
    }
}

#[cfg(feature = "opus")]
impl Drop for OpusEncoder {
    fn drop(&mut self) {
        unsafe { opus_ffi::opus_encoder_destroy(self.st) };
    }
}

/// Opus 解码器（含 PLC：丢包时用 `None` 生成补偿帧）
#[cfg(feature = "opus")]
pub struct OpusDecoder {
    st: *mut opus_ffi::OpusDecoder,
    channels: u16,
}

#[cfg(feature = "opus")]
unsafe impl Send for OpusDecoder {}

#[cfg(feature = "opus")]
impl OpusDecoder {
    pub fn new(channels: u16) -> Result<Self> {
        let mut err: i32 = 0;
        let st = unsafe {
            opus_ffi::opus_decoder_create(OPUS_SAMPLE_RATE as i32, channels as i32, &mut err)
        };
        if st.is_null() || err != 0 {
            return Err(if err != 0 {
                opus_err(err)
            } else {
                anyhow!("opus_decoder_create 返回空指针")
            });
        }
        Ok(Self { st, channels })
    }

    /// 解码一包；`packet = None` 表示丢包，走 PLC（丢包隐藏）。
    /// 返回实际写入 `out` 的样本数（每声道交织）。
    pub fn decode(&mut self, packet: Option<&[u8]>, out: &mut [i16]) -> Result<usize> {
        let (ptr, len) = match packet {
            Some(p) if !p.is_empty() => (p.as_ptr(), p.len() as i32),
            _ => (std::ptr::null(), 0),
        };
        let max = (out.len() / self.channels.max(1) as usize) as i32;
        let n = unsafe {
            opus_ffi::opus_decode(
                self.st,
                ptr,
                len,
                out.as_mut_ptr(),
                max,
                // decode_fec=0：带内 FEC 的恢复依赖上一包的副本，
                // 我们在 `seq_gap` 检出丢包时先尝试 FEC 再退 PLC，见 audio.rs
                0,
            )
        };
        if n < 0 {
            return Err(opus_err(n));
        }
        Ok((n as usize) * self.channels.max(1) as usize)
    }
}

#[cfg(feature = "opus")]
impl Drop for OpusDecoder {
    fn drop(&mut self) {
        unsafe { opus_ffi::opus_decoder_destroy(self.st) };
    }
}

/// 未启用 `opus` feature 时的占位：保留同名 API，任何构造都返回明确错误，
/// 上层据此自动回退裸 PCM（不 panic、不影响会话）。
#[cfg(not(feature = "opus"))]
pub struct OpusEncoder;

#[cfg(not(feature = "opus"))]
impl OpusEncoder {
    pub fn new(_channels: u16) -> Result<Self> {
        Err(anyhow!("本构建未启用 opus feature（libopus 未链接）"))
    }
    pub fn set_bitrate(&mut self, _bps: u32) {}
    pub fn bitrate(&self) -> u32 {
        0
    }
    pub fn set_packet_loss(&mut self, _permille: u32) {}
    pub fn set_dtx(&mut self, _on: bool) {}
    pub fn dtx(&self) -> bool {
        false
    }
    pub fn encode(&mut self, _pcm: &[i16]) -> Result<Option<Vec<u8>>> {
        Err(anyhow!("本构建未启用 opus feature"))
    }
}

#[cfg(not(feature = "opus"))]
pub struct OpusDecoder;

#[cfg(not(feature = "opus"))]
impl OpusDecoder {
    pub fn new(_channels: u16) -> Result<Self> {
        Err(anyhow!("本构建未启用 opus feature（libopus 未链接）"))
    }
    pub fn decode(&mut self, _packet: Option<&[u8]>, _out: &mut [i16]) -> Result<usize> {
        Err(anyhow!("本构建未启用 opus feature"))
    }
}

// ============================================================
// 自适应策略（纯函数，便于单测）
// ============================================================
/// 根据丢包率与可用吞吐决定 Opus 目标码率（bps）。
///
/// 音频优先级：宁可降到 16kbps 也要保住连续性，视频已经占满带宽时音频再加码率
/// 只会让两者一起卡。
pub fn adaptive_audio_bitrate(loss_permille: u32, goodput_kbps: u32) -> u32 {
    if loss_permille >= 120 || (goodput_kbps > 0 && goodput_kbps < 320) {
        // 严重拥塞：16kbps 单声道保底（Opus 在 16k 仍可懂）
        16_000
    } else if loss_permille >= 50 || (goodput_kbps > 0 && goodput_kbps < 700) {
        24_000
    } else if goodput_kbps >= 2_000 && loss_permille == 0 {
        40_000
    } else {
        32_000
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opus_frame_roundtrip() {
        let payload = [1u8, 2, 3, 4, 5];
        let pkt = build_opus_frame(7, FLAG_STEREO | FLAG_DTX, &payload);
        assert_eq!(pkt.len(), OPUS_HEADER_LEN + payload.len());
        let f = parse_frame(&pkt);
        assert_eq!(f.header.codec, Codec::Opus);
        assert_eq!(f.header.seq, 7);
        assert_eq!(f.header.flags, FLAG_STEREO | FLAG_DTX);
        assert_eq!(f.payload, &payload[..]);
    }

    #[test]
    fn legacy_pcm_without_magic_is_pcm() {
        // 旧被控端：裸 PCM，绝不能被误判成 Opus
        let pcm = pcm_to_bytes(&[1, -1, 300, -300]);
        let f = parse_frame(&pcm);
        assert_eq!(f.header.codec, Codec::Pcm16);
        assert_eq!(f.payload, &pcm[..]);
    }

    #[test]
    fn short_or_bad_version_falls_back_to_pcm() {
        // 只要头不完整就按 PCM，避免半包/坏包导致解码 panic
        assert_eq!(parse_frame(&OPUS_MAGIC).header.codec, Codec::Pcm16);
        let mut bad = build_opus_frame(1, 0, &[9, 9]);
        bad[4] = 99; // 未来版本
        assert_eq!(parse_frame(&bad).header.codec, Codec::Pcm16);
    }

    #[test]
    fn pcm_bytes_roundtrip() {
        let src = [-32768i16, -1, 0, 1, 32767];
        assert_eq!(bytes_to_pcm(&pcm_to_bytes(&src)), src);
        // 奇数字节：丢弃最后 1 字节，不 panic
        assert_eq!(bytes_to_pcm(&[1, 0, 2]), vec![1]);
        assert!(bytes_to_pcm(&[]).is_empty());
    }

    #[test]
    fn seq_gap_detects_loss_and_wraparound() {
        assert_eq!(seq_gap(10, 11), (0, false));
        assert_eq!(seq_gap(10, 13), (2, false));
        assert_eq!(seq_gap(255, 0), (0, false));
        // 回绕 + 丢 1 包
        assert_eq!(seq_gap(255, 1), (1, false));
        // 大幅跳变视为乱序而不是狂丢包
        let (n, odd) = seq_gap(0, 200);
        assert_eq!(n, 0);
        assert!(odd);
    }

    #[test]
    fn choose_codec_requires_both_sides() {
        assert_eq!(choose_codec(true, true), Codec::Opus);
        assert_eq!(choose_codec(true, false), Codec::Pcm16);
        assert_eq!(choose_codec(false, true), Codec::Pcm16);
        // 本构建默认不开 opus，因此默认协商结果必须是 PCM
        if !opus_compiled() {
            assert_eq!(choose_codec(opus_compiled(), true), Codec::Pcm16);
        }
    }

    #[test]
    fn resample_passthrough_and_lengths() {
        let src: Vec<i16> = (0..100).collect();
        assert_eq!(resample(&src, 16_000, 1, 16_000, 1), src);
        // 48k → 16k：长度 1/3
        let src = vec![1000i16; 96];
        let out = resample(&src, 48_000, 1, 16_000, 1);
        assert_eq!(out.len(), 32);
        assert!(out.iter().all(|&s| (s - 1000).abs() <= 1));
    }

    #[test]
    fn resample_downmix_and_upmix() {
        // 立体声 (100,200) → mono 取平均 150
        let src = vec![100i16, 200, 100, 200];
        let out = resample(&src, 48_000, 2, 48_000, 1);
        assert_eq!(out, vec![150, 150]);
        // mono → 立体声复制
        let src = vec![10i16, -10];
        let out = resample(&src, 48_000, 1, 48_000, 2);
        assert_eq!(out, vec![10, 10, -10, -10]);
    }

    #[test]
    fn streaming_resampler_identity_keeps_samples() {
        let mut rs = StreamingResampler::new(48_000, 48_000, 1, 1);
        let mut out = Vec::new();
        let block: Vec<i16> = (0..480).map(|i| (i % 100) as i16).collect();
        rs.push(&block, &mut out);
        // 第一块会带 2 帧历史延迟，样本总数应接近输入
        assert!(
            out.len() >= block.len() - 2 && out.len() <= block.len() + 2,
            "输出长度 {} 与输入 {} 偏差过大",
            out.len(),
            block.len()
        );
        // 第二块之后总数必须严格线性（不随时间累积漂移）
        let before = out.len();
        rs.push(&block, &mut out);
        assert_eq!(out.len() - before, block.len());
    }

    #[test]
    fn streaming_resampler_downsample_is_continuous() {
        // 48k → 16k：输出应为输入的 1/3，且相邻样本差值小（无相位跳变）
        let mut rs = StreamingResampler::new(48_000, 16_000, 1, 1);
        let mut out = Vec::new();
        for blk in 0..4 {
            let block: Vec<i16> = (0..480)
                .map(|i| {
                    let t = (blk * 480 + i) as f64;
                    ((t * 0.05).sin() * 8000.0) as i16
                })
                .collect();
            rs.push(&block, &mut out);
        }
        assert!(out.len() >= 600, "输出过少: {}", out.len());
        let max_step = out
            .windows(2)
            .map(|w| (w[1] as i32 - w[0] as i32).abs())
            .max()
            .unwrap_or(0);
        assert!(max_step < 4000, "存在相位跳变，最大步进 {max_step}");
    }

    #[test]
    fn adaptive_bitrate_degrades_under_loss() {
        assert_eq!(adaptive_audio_bitrate(0, 0), 32_000);
        assert_eq!(adaptive_audio_bitrate(200, 5_000), 16_000);
        assert_eq!(adaptive_audio_bitrate(60, 5_000), 24_000);
        // 吞吐很低时即便没丢包也要降
        assert_eq!(adaptive_audio_bitrate(0, 200), 16_000);
        assert_eq!(adaptive_audio_bitrate(0, 3_000), 40_000);
        // 边界不 panic
        assert_eq!(adaptive_audio_bitrate(u32::MAX, u32::MAX), 16_000);
    }

    #[test]
    fn frame_samples_is_20ms() {
        assert_eq!(frame_samples(48_000), 960);
        assert_eq!(frame_samples(16_000), 320);
    }
}
