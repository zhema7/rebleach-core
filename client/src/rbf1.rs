//! RBF1：Web 只读查看端在信令 WebSocket 上承载的媒体帧。
//!
//! 契约见服务端 `feat/web-viewer` 的 `docs/Phase2-WebViewer-协议.md` §6：
//! ```text
//! 偏移 长度 字段
//! 0    4    magic = "RBF1"
//! 4    1    kind     0=视频 1=音频
//! 5    1    flags    bit0=关键帧 bit1=后续还有同 seq 分片
//! 6    4    seq      u32 BE，单调递增
//! 10   8    ts_ms    u64 BE，采集时刻（毫秒）
//! 18   2    w_or_rate u16 BE（视频=编码宽，音频=采样率）
//! 20   2    h_or_ch  u16 BE（视频=编码高，音频=声道数）
//! 22   n    payload  视频=Annex-B 访问单元，音频=s16le 交织 PCM
//! ```
//! 与 DataChannel 的媒体分片协议（`media.rs` 的 MAGIC 头 + FEC）**互不复用**：
//! WS 本身可靠有序，不需要 FEC，也不需要 1100 字节小片；单帧上限默认 256 KiB。
use crate::recorder::{parse_sps, split_annex_b};

/// 魔数
pub const MAGIC: &[u8; 4] = b"RBF1";
/// 固定头长
pub const HEADER_LEN: usize = 22;
/// 视频帧
pub const KIND_VIDEO: u8 = 0;
/// 音频帧
pub const KIND_AUDIO: u8 = 1;
/// flags.bit0 = 关键帧（视频）
pub const FLAG_KEY: u8 = 0b0000_0001;
/// flags.bit1 = 后面还有同 seq 分片
pub const FLAG_MORE: u8 = 0b0000_0010;
/// 服务端 `--ws-max-frame` 默认值：单帧上限 256 KiB
pub const DEFAULT_MAX_FRAME: usize = 256 * 1024;

/// RBF1 帧头
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub kind: u8,
    pub flags: u8,
    pub seq: u32,
    pub ts_ms: u64,
    pub w_or_rate: u16,
    pub h_or_ch: u16,
}

impl Header {
    /// 是否关键帧
    pub fn key(&self) -> bool {
        self.flags & FLAG_KEY != 0
    }

    /// 后面是否还有同 seq 分片
    pub fn more(&self) -> bool {
        self.flags & FLAG_MORE != 0
    }

    /// 编码成 22 字节头（大端）
    pub fn encode(&self) -> [u8; HEADER_LEN] {
        let mut b = [0u8; HEADER_LEN];
        b[..4].copy_from_slice(MAGIC);
        b[4] = self.kind;
        b[5] = self.flags;
        b[6..10].copy_from_slice(&self.seq.to_be_bytes());
        b[10..18].copy_from_slice(&self.ts_ms.to_be_bytes());
        b[18..20].copy_from_slice(&self.w_or_rate.to_be_bytes());
        b[20..22].copy_from_slice(&self.h_or_ch.to_be_bytes());
        b
    }

    /// 解析帧头；不是 RBF1 / 长度不足 / kind 非法都返回 None
    pub fn decode(buf: &[u8]) -> Option<(Header, &[u8])> {
        if buf.len() < HEADER_LEN || &buf[..4] != MAGIC {
            return None;
        }
        let kind = buf[4];
        if kind > KIND_AUDIO {
            return None;
        }
        let h = Header {
            kind,
            flags: buf[5],
            seq: u32::from_be_bytes([buf[6], buf[7], buf[8], buf[9]]),
            ts_ms: u64::from_be_bytes([
                buf[10], buf[11], buf[12], buf[13], buf[14], buf[15], buf[16], buf[17],
            ]),
            w_or_rate: u16::from_be_bytes([buf[18], buf[19]]),
            h_or_ch: u16::from_be_bytes([buf[20], buf[21]]),
        };
        Some((h, &buf[HEADER_LEN..]))
    }
}

/// 把一帧切成若干 RBF1 帧：除最后一片外都置 `FLAG_MORE`。
///
/// `max_frame` 是服务端允许的单条 WS 帧上限（含 22 字节头）；
/// 传 0 或小于头长时按 [`DEFAULT_MAX_FRAME`] 处理，保证不会生成空分片。
pub fn fragment(
    seq: u32,
    kind: u8,
    key: bool,
    ts_ms: u64,
    w_or_rate: u16,
    h_or_ch: u16,
    payload: &[u8],
    max_frame: usize,
) -> Vec<Vec<u8>> {
    let limit = if max_frame > HEADER_LEN {
        max_frame
    } else {
        DEFAULT_MAX_FRAME
    };
    let chunk = limit - HEADER_LEN;
    let mut out = Vec::with_capacity(payload.len().div_ceil(chunk).max(1));
    let mut rest = payload;
    loop {
        let take = rest.len().min(chunk);
        let (head, tail) = rest.split_at(take);
        let more = !tail.is_empty();
        let mut flags = 0u8;
        if key {
            flags |= FLAG_KEY;
        }
        if more {
            flags |= FLAG_MORE;
        }
        let h = Header {
            kind,
            flags,
            seq,
            ts_ms,
            w_or_rate,
            h_or_ch,
        };
        let mut v = Vec::with_capacity(HEADER_LEN + take);
        v.extend_from_slice(&h.encode());
        v.extend_from_slice(head);
        out.push(v);
        if !more {
            break;
        }
        rest = tail;
    }
    out
}

/// 一个重组完成的帧
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub kind: u8,
    pub key: bool,
    pub seq: u32,
    pub ts_ms: u64,
    pub w_or_rate: u16,
    pub h_or_ch: u16,
    pub data: Vec<u8>,
}

impl Frame {
    /// 视频帧宽（音频帧返回 0）
    pub fn width(&self) -> u16 {
        if self.kind == KIND_VIDEO { self.w_or_rate } else { 0 }
    }

    /// 视频帧高（音频帧返回声道数）
    pub fn height(&self) -> u16 {
        if self.kind == KIND_VIDEO { self.h_or_ch } else { 0 }
    }
}

/// 按 `seq` 重组分片。
///
/// WS 是可靠有序的，所以"乱序"只可能来自发送端重排；这里仍按契约处理：
/// - 收到 `MORE=1` 开新一轮，后续同 `seq` 追加，`MORE=0` 收尾；
/// - 新一轮的 `seq` 与进行中的不同 → 丢弃残缺帧并计入 `incomplete`；
/// - 单片（`MORE=0`）直接出帧，不进缓冲。
#[derive(Debug, Default)]
pub struct Assembler {
    /// 按 kind 分开累积：视频与音频的 seq 各自独立，交错到达是常态
    pending: [Option<Pending>; 2],
    frames: u64,
    incomplete: u64,
    invalid: u64,
}

#[derive(Debug)]
struct Pending {
    /// 分片所属的帧序号（收尾片必须与之相同）
    seq: u32,
    /// 已累积的负载
    data: Vec<u8>,
}

impl Assembler {
    pub fn new() -> Self {
        Self::default()
    }

    /// 已完成的帧数
    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// 因分片不完整被丢弃的帧数
    pub fn incomplete(&self) -> u64 {
        self.incomplete
    }

    /// 非法帧（非 RBF1 / 长度不足）计数
    pub fn invalid(&self) -> u64 {
        self.invalid
    }

    /// 喂一条 WS 二进制帧，返回可交付的完整帧
    pub fn push(&mut self, bytes: &[u8]) -> Option<Frame> {
        let Some((h, payload)) = Header::decode(bytes) else {
            self.invalid += 1;
            return None;
        };
        let slot = (h.kind as usize).min(1);
        if h.more() {
            match &mut self.pending[slot] {
                Some(p) if p.seq == h.seq => {
                    p.data.extend_from_slice(payload);
                    return None;
                }
                _ => {
                    if self.pending[slot].is_some() {
                        self.incomplete += 1;
                    }
                    self.pending[slot] = Some(Pending {
                        seq: h.seq,
                        data: payload.to_vec(),
                    });
                    return None;
                }
            }
        }
        // MORE=0：收尾（只收同 kind 的 pending，另一条流不受影响）
        let mut data = match self.pending[slot].take() {
            Some(p) if p.seq == h.seq => p.data,
            Some(_) => {
                self.incomplete += 1;
                Vec::new()
            }
            None => Vec::new(),
        };
        data.extend_from_slice(payload);
        self.frames += 1;
        Some(Frame {
            kind: h.kind,
            key: h.key(),
            seq: h.seq,
            ts_ms: h.ts_ms,
            w_or_rate: h.w_or_rate,
            h_or_ch: h.h_or_ch,
            data,
        })
    }

    /// 连接结束时调用：丢弃两条流各自的残缺帧
    pub fn flush(&mut self) {
        for slot in 0..2 {
            if self.pending[slot].take().is_some() {
                self.incomplete += 1;
            }
        }
    }
}

/// 从 Annex-B 访问单元里取视频宽高（SPS 解析）。
///
/// Web 页面用 `SPS` 推导 `avc1.PPCCLL`，服务端也用这两个字段做展示；
/// 解析不出来时返回 `(0, 0)`，页面会退回到解码器上报的尺寸。
pub fn au_dimensions(au: &[u8]) -> (u16, u16) {
    for nal in split_annex_b(au) {
        if let Some(info) = parse_sps(nal) {
            return (info.width as u16, info.height as u16);
        }
    }
    (0, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_au() -> Vec<u8> {
        // SPS + PPS + IDR 的语法占位：这里只验证分片/重组，不依赖真实码流
        let mut v = vec![0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e, 0x95, 0xa8, 0x14, 0x01];
        v.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xce, 0x3c, 0x80]);
        v.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00, 0x33, 0xff]);
        v
    }

    #[test]
    fn header_roundtrip_matches_contract_layout() {
        let h = Header {
            kind: KIND_VIDEO,
            flags: FLAG_KEY,
            seq: 0x0102_0304,
            ts_ms: 0x0000_0001_0000_0002,
            w_or_rate: 640,
            h_or_ch: 360,
        };
        let b = h.encode();
        assert_eq!(&b[..4], b"RBF1");
        assert_eq!(b[4], 0);
        assert_eq!(b[5], 1);
        assert_eq!(&b[6..10], &[1, 2, 3, 4], "seq 必须大端");
        assert_eq!(&b[10..18], &[0, 0, 0, 1, 0, 0, 0, 2], "ts_ms 必须大端 u64");
        assert_eq!(&b[18..20], &[0x02, 0x80], "宽必须大端 u16");
        assert_eq!(&b[20..22], &[0x01, 0x68], "高必须大端 u16");
        assert_eq!(HEADER_LEN, 22);
        let (got, rest) = Header::decode(&b).unwrap();
        assert_eq!(got, h);
        assert!(rest.is_empty());
    }

    #[test]
    fn decode_rejects_bad_magic_kind_and_short_frame() {
        assert!(Header::decode(b"RBF0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0").is_none());
        let mut b = Header {
            kind: KIND_VIDEO,
            flags: 0,
            seq: 0,
            ts_ms: 0,
            w_or_rate: 0,
            h_or_ch: 0,
        }
        .encode();
        b[4] = 2;
        assert!(Header::decode(&b).is_none(), "kind 只能是 0/1");
        assert!(Header::decode(&b[..21]).is_none(), "短于 22 字节必须拒绝");
    }

    #[test]
    fn small_frame_is_single_fragment_without_more_flag() {
        let au = sample_au();
        let frames = fragment(1, KIND_VIDEO, true, 1000, 640, 360, &au, DEFAULT_MAX_FRAME);
        assert_eq!(frames.len(), 1);
        let (h, payload) = Header::decode(&frames[0]).unwrap();
        assert!(h.key() && !h.more());
        assert_eq!((h.seq, h.ts_ms, h.w_or_rate, h.h_or_ch), (1, 1000, 640, 360));
        assert_eq!(payload, au.as_slice());
    }

    #[test]
    fn large_frame_splits_and_reassembles_exactly() {
        let au: Vec<u8> = (0..9000u32).map(|i| (i % 251) as u8).collect();
        let max = HEADER_LEN + 4000; // 每片 4000 字节负载
        let parts = fragment(7, KIND_VIDEO, true, 42, 1280, 720, &au, max);
        assert_eq!(parts.len(), 3);
        for p in &parts {
            assert!(p.len() <= max, "分片不能超过服务端单帧上限");
        }
        let mut a = Assembler::new();
        let mut got = None;
        for p in &parts {
            if let Some(f) = a.push(p) {
                got = Some(f);
            }
        }
        let f = got.expect("最后一片应出帧");
        assert_eq!(f.data, au);
        assert!(f.key);
        assert_eq!((f.w_or_rate, f.h_or_ch), (1280, 720));
        assert_eq!((a.frames(), a.incomplete(), a.invalid()), (1, 0, 0));
    }

    #[test]
    fn single_fragment_frames_pass_through_and_invalid_are_counted() {
        let mut a = Assembler::new();
        let frag = fragment(3, KIND_VIDEO, false, 5, 0, 0, b"abc", DEFAULT_MAX_FRAME);
        let f = a.push(&frag[0]).unwrap();
        assert_eq!(f.data, b"abc");
        assert!(!f.key);
        assert!(a.push(b"not-rbf1").is_none());
        assert_eq!(a.invalid(), 1);
        assert_eq!(a.frames(), 1);
    }

    #[test]
    fn interrupted_sequence_drops_partial_frame() {
        let au: Vec<u8> = vec![9u8; 100];
        let max = HEADER_LEN + 30;
        let a_parts = fragment(10, KIND_VIDEO, true, 1, 0, 0, &au, max);
        let b_payload = vec![7u8; 100];
        let b_parts = fragment(11, KIND_VIDEO, false, 2, 0, 0, &b_payload, max);
        let mut a = Assembler::new();
        assert!(a.push(&a_parts[0]).is_none());
        // 新 seq 的 MORE=1 到来：上一轮残缺被计数
        assert!(a.push(&b_parts[0]).is_none());
        assert_eq!(a.incomplete(), 1);
        a.flush();
        assert_eq!(a.incomplete(), 2);
        assert_eq!(a.frames(), 0);
    }

    #[test]
    fn audio_frames_do_not_break_a_fragmented_video_frame() {
        // 视频 seq=5 两片之间插入音频 seq=0 单片：两条流 seq 独立，互不干扰
        let au: Vec<u8> = (0..6000u32).map(|i| (i % 251) as u8).collect();
        let parts = fragment(5, KIND_VIDEO, true, 10, 640, 360, &au, HEADER_LEN + 2000);
        assert_eq!(parts.len(), 3);
        let audio = fragment(0, KIND_AUDIO, false, 11, 48000, 2, &[0u8; 3840], DEFAULT_MAX_FRAME);
        let mut a = Assembler::new();
        let mut video = None;
        let mut audios = 0;
        for (i, p) in parts.iter().enumerate() {
            // 每片视频之间插一帧音频
            if let Some(f) = a.push(&audio[0]) {
                assert_eq!(f.kind, KIND_AUDIO);
                audios += 1;
            }
            if let Some(f) = a.push(p) {
                video = Some(f);
            }
            let _ = i;
        }
        let v = video.expect("视频应完整重组");
        assert_eq!(v.data, au);
        assert_eq!(audios, 3);
        assert_eq!(a.incomplete(), 0, "音频不该打断视频分片");
    }

    #[test]
    fn audio_frame_carries_rate_and_channels() {
        let pcm = vec![0u8; 3840];
        let parts = fragment(1, KIND_AUDIO, true, 20, 48000, 2, &pcm, DEFAULT_MAX_FRAME);
        let (h, _) = Header::decode(&parts[0]).unwrap();
        assert_eq!((h.kind, h.w_or_rate, h.h_or_ch), (KIND_AUDIO, 48000, 2));
        let mut a = Assembler::new();
        let f = a.push(&parts[0]).unwrap();
        assert_eq!(f.width(), 0);
        assert_eq!(f.height(), 0);
        assert_eq!(f.data.len(), 3840);
    }

    #[test]
    fn au_dimensions_falls_back_to_zero_without_sps() {
        assert_eq!(au_dimensions(&[0, 0, 0, 1, 0x65, 0x88]), (0, 0));
        assert_eq!(au_dimensions(&[]), (0, 0));
    }
}
