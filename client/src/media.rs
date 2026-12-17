//! M1 媒体帧协议：18 字节帧头 + 1100B 分片，在不可靠、无序的 DataChannel 上重组。
//!
//! 设计要点（见《下一阶段网络与传输优化方案》4.2）：
//! - 每个 SCTP 消息 = 18B 帧头 + ≤1100B 负载，避免 IP 分片；
//! - 只维护"当前正在拼的一帧"，收到更新的 frame_seq 立即丢弃未拼完的旧帧；
//! - 缺片 / 超时 → 丢整帧并请求关键帧（限流 1 次/秒）；
//! - 关键帧允许更长等待（500ms），但不阻塞后续帧。
//!
//! 输出的完整帧格式与旧 `FrameAssembler` 一致：`[1B key][Annex-B]`。
//!
//! ## 关键帧 FEC（本版新增，向后兼容）
//!
//! 关键帧被切成几十片时，1% 的包丢失就足以让整帧失败（1-(1-p)^n）。为此对**关键帧**
//! 追加 1–2 个 XOR 修复包：
//!
//! - 修复包复用同一帧头，`flags & FLAG_FEC` 置位，`frag_cnt` 仍是**数据分片数**，
//!   `frag_idx = frag_cnt + repair_idx`；
//! - 修复包负载前置 6 字节元信息：`[repair_idx u8][r_count u8][frame_len u32 LE]`，
//!   随后是 `group_max_len` 字节的 XOR 结果；
//! - 分组规则：数据分片 `i` 属于组 `i % r_count`，第 r 个修复包 = 该组所有分片的 XOR；
//! - 接收端只有在"恰好缺 1 片"且该组的修复包已到达时才尝试重建，重建失败保持原行为。
//!
//! 关键点：**旧接收端会把这些包当成非法分片直接忽略**（`frag_idx >= frag_cnt`），
//! 因此不需要协议版本协商，也不需要双端同步上线。

/// 帧头魔数（'R'），用于与旧版 `[seq:4][len:4]` / 纯净 Annex-B 区分。
pub const MAGIC: u8 = 0x52;
pub const VERSION: u8 = 1;
pub const HDR_LEN: usize = 18;
/// 单分片负载上限：1100B + 18B 头 ≪ 常见 1400 MTU，避免 IP 层分片。
pub const FRAG_BYTES: usize = 1100;
/// 单帧上限，防异常头导致巨额分配
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

const FLAG_KEY: u8 = 0x01;
const FLAG_LAST: u8 = 0x02;
/// 修复包标志（本版新增，旧实现不会读取该位，只按 frag_idx 判非法）
const FLAG_FEC: u8 = 0x04;
/// 单个关键帧最多携带的修复包数量
pub const MAX_FEC_REPAIRS: u16 = 2;
/// 修复包元信息：repair_idx(1) + r_count(1) + frame_len(4)
pub const FEC_META_LEN: usize = 6;

/// 非关键帧缺片/超时的等待上限
const WAIT_MS: u64 = 200;
/// 关键帧缺片/超时的等待上限
const WAIT_KEY_MS: u64 = 500;
/// 关键帧请求最小间隔
const KEYFRAME_REQ_INTERVAL_MS: u64 = 1000;

/// 给多少个数据分片配几个修复包。
/// 分片太少时 FEC 得不偿失（修复包本身又是一个包），因此设下限；
/// 上限固定 2，保证单个关键帧的 FEC 额外开销 < 一块分片量级。
pub fn fec_repairs_for(frag_cnt: u16) -> u16 {
    if frag_cnt >= 32 {
        2
    } else if frag_cnt >= 8 {
        1
    } else {
        0
    }
}

/// 把一整帧切成若干分片消息（每个都是可直接 `dc.send` 的完整 SCTP 消息）。
pub fn fragment_frame(
    frame_seq: u32,
    capture_ts_ms: u32,
    key: bool,
    w: u16,
    h: u16,
    data: &[u8],
) -> Vec<Vec<u8>> {
    let frag_cnt = data.len().div_ceil(FRAG_BYTES).max(1) as u16;
    let mut out = Vec::with_capacity(frag_cnt as usize);
    for (idx, chunk) in data.chunks(FRAG_BYTES).enumerate() {
        let idx = idx as u16;
        out.push(build_msg(
            frame_seq,
            capture_ts_ms,
            key,
            w,
            h,
            idx,
            frag_cnt,
            false,
            chunk,
        ));
    }
    out
}

/// 组一个分片/修复包。`fec` 为真时表示这是一个 XOR 修复包。
#[allow(clippy::too_many_arguments)]
fn build_msg(
    frame_seq: u32,
    capture_ts_ms: u32,
    key: bool,
    w: u16,
    h: u16,
    frag_idx: u16,
    frag_cnt: u16,
    fec: bool,
    chunk: &[u8],
) -> Vec<u8> {
    let mut msg = Vec::with_capacity(HDR_LEN + chunk.len());
    let mut flags = 0u8;
    if key {
        flags |= FLAG_KEY;
    }
    if !fec && frag_idx + 1 == frag_cnt {
        flags |= FLAG_LAST;
    }
    if fec {
        flags |= FLAG_FEC;
    }
    msg.push(MAGIC);
    msg.push((VERSION << 4) | flags);
    msg.extend_from_slice(&frame_seq.to_le_bytes());
    msg.extend_from_slice(&frag_idx.to_le_bytes());
    msg.extend_from_slice(&frag_cnt.to_le_bytes());
    msg.extend_from_slice(&capture_ts_ms.to_le_bytes());
    msg.extend_from_slice(&w.to_le_bytes());
    msg.extend_from_slice(&h.to_le_bytes());
    msg.extend_from_slice(chunk);
    msg
}

/// 切分数据分片，并按需追加关键帧修复包。
///
/// 返回的向量里前 `frag_cnt` 个是数据分片，其余是修复包（可乱序发送）。
pub fn fragment_frame_with_fec(
    frame_seq: u32,
    capture_ts_ms: u32,
    key: bool,
    w: u16,
    h: u16,
    data: &[u8],
) -> Vec<Vec<u8>> {
    let mut out = fragment_frame(frame_seq, capture_ts_ms, key, w, h, data);
    if !key {
        return out;
    }
    let frag_cnt = out.len() as u16;
    let r_count = fec_repairs_for(frag_cnt);
    if r_count == 0 || r_count > MAX_FEC_REPAIRS {
        return out;
    }
    let frame_len = data.len() as u32;
    let groups = r_count as usize;
    // 每组取本组最长分片作为 XOR 长度
    let mut group_max = vec![0usize; groups];
    for (i, chunk) in data.chunks(FRAG_BYTES).enumerate() {
        let g = i % groups;
        group_max[g] = group_max[g].max(chunk.len());
    }
    for g in 0..groups {
        let mut acc = vec![0u8; group_max[g]];
        for (i, chunk) in data.chunks(FRAG_BYTES).enumerate() {
            if i % groups != g {
                continue;
            }
            for (k, b) in chunk.iter().enumerate() {
                acc[k] ^= b;
            }
        }
        let mut payload = Vec::with_capacity(FEC_META_LEN + acc.len());
        payload.push(g as u8);
        payload.push(r_count as u8);
        payload.extend_from_slice(&frame_len.to_le_bytes());
        payload.extend_from_slice(&acc);
        let msg = build_msg(
            frame_seq,
            capture_ts_ms,
            key,
            w,
            h,
            frag_cnt + g as u16,
            frag_cnt,
            true,
            &payload,
        );
        out.push(msg);
    }
    out
}

/// 是否是 M1 媒体帧（否则交给旧版 FrameAssembler 处理）
pub fn is_media_frame(msg: &[u8]) -> bool {
    msg.len() > HDR_LEN && msg[0] == MAGIC && (msg[1] >> 4) == VERSION
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Header {
    key: bool,
    frame_seq: u32,
    frag_idx: u16,
    frag_cnt: u16,
    fec: bool,
    /// 采集时刻（进程启动起的毫秒数），录制端用它做 MP4 时间轴
    capture_ts_ms: u32,
    /// 采集宽高（当前发送端填 0，录制端优先从 SPS 解析）
    w: u16,
    h: u16,
}

fn parse_header(msg: &[u8]) -> Option<Header> {
    if !is_media_frame(msg) {
        return None;
    }
    let flags = msg[1] & 0x0f;
    let frag_cnt = u16::from_le_bytes([msg[8], msg[9]]);
    if frag_cnt == 0 {
        return None;
    }
    let frag_idx = u16::from_le_bytes([msg[6], msg[7]]);
    let fec = flags & FLAG_FEC != 0;
    if fec {
        // 修复包：frag_idx = frag_cnt + repair_idx
        if frag_idx < frag_cnt || frag_idx - frag_cnt >= MAX_FEC_REPAIRS {
            return None;
        }
        if msg.len() < HDR_LEN + FEC_META_LEN {
            return None;
        }
    } else if frag_idx >= frag_cnt {
        return None;
    }
    Some(Header {
        key: flags & FLAG_KEY != 0,
        frame_seq: u32::from_le_bytes([msg[2], msg[3], msg[4], msg[5]]),
        frag_idx,
        frag_cnt,
        fec,
        capture_ts_ms: u32::from_le_bytes([msg[10], msg[11], msg[12], msg[13]]),
        w: u16::from_le_bytes([msg[14], msg[15]]),
        h: u16::from_le_bytes([msg[16], msg[17]]),
    })
}

/// 一个已收到的修复包
#[derive(Debug, Clone)]
struct Repair {
    frame_len: u32,
    r_count: u8,
    payload: Vec<u8>,
}

/// 接收侧重组成帧。
#[derive(Default)]
pub struct MediaReassembler {
    seq: Option<u32>,
    key: bool,
    frag_cnt: u16,
    received: u16,
    frags: Vec<Option<Vec<u8>>>,
    started_ms: u64,
    /// 本帧已收到的修复包（按 repair_idx 对齐）
    repairs: Vec<Option<Repair>>,
    /// 成功重组帧数
    pub frames: u64,
    /// 丢弃的整帧数
    pub lost: u64,
    /// 通过 FEC 重建成功的分片数（观测用）
    pub fec_recovered: u64,
    /// 成功重组帧的负载字节数
    pub bytes: u64,
    /// 上一完整帧的到达时刻（用于反馈窗口统计）
    pub last_frame_ms: u64,
    /// 最近一帧的采集时间戳（发送端 `capture_ts_ms`，录制端做时间轴用）
    last_capture_ts_ms: u32,
    /// 最近一帧的采集宽高（发送端可能填 0，见 `media::Header`）
    last_w: u16,
    last_h: u16,
    /// 最近一次成功重组的 frame_seq：更旧的分片直接忽略
    last_done: Option<u32>,
    need_keyframe: bool,
    last_req_ms: Option<u64>,
    // 抖动估计：到达间隔相对均值的偏差（EWMA）
    last_msg_ms: u64,
    avg_interval: f32,
    jitter: f32,
}

impl MediaReassembler {
    pub fn new() -> Self {
        Self::default()
    }

    /// 喂入一个 SCTP 消息。凑齐一帧时返回 `[1B key][Annex-B]`。
    pub fn feed(&mut self, msg: &[u8], now_ms: u64) -> Option<Vec<u8>> {
        let h = parse_header(msg)?;
        self.track_jitter(now_ms);

        if (h.frag_cnt as usize).saturating_mul(FRAG_BYTES) > MAX_FRAME_BYTES {
            return None;
        }

        // 已经完成过更新的帧：迟到的旧分片一律丢弃
        if let Some(done) = self.last_done
            && (h.frame_seq == done || !is_newer(h.frame_seq, done))
        {
            return None;
        }

        if h.fec {
            // 修复包不推进帧状态：只对"当前正在拼的帧"生效。
            // 若它比当前帧新，先等数据分片到达（首片会 begin 并清空修复包）。
            if self.seq == Some(h.frame_seq) {
                self.store_repair(&h, &msg[HDR_LEN..]);
                if self.try_recover() {
                    return self.complete(now_ms);
                }
            }
            return None;
        }

        match self.seq {
            Some(cur) if h.frame_seq == cur => {}
            Some(cur) if is_newer(h.frame_seq, cur) => {
                // 更新的帧到了：旧帧已不可能拼完，立即丢弃（不等超时）
                if self.received < self.frag_cnt {
                    self.lost += 1;
                    self.need_keyframe = true;
                }
                self.begin(h, now_ms);
            }
            Some(_) => return None, // 迟到的旧帧分片，直接丢
            None => self.begin(h, now_ms),
        }

        let slot = &mut self.frags[h.frag_idx as usize];
        if slot.is_none() {
            *slot = Some(msg[HDR_LEN..].to_vec());
            self.received += 1;
        }
        if self.received < self.frag_cnt {
            // 只有"缺口不超过修复包数量"时才值得尝试重建，避免大帧上反复全量扫描
            if self.received + MAX_FEC_REPAIRS >= self.frag_cnt && self.try_recover() {
                return self.complete(now_ms);
            }
            return None;
        }
        self.complete(now_ms)
    }

    /// 收齐后按序拼接，返回 `[1B key][Annex-B]`
    fn complete(&mut self, now_ms: u64) -> Option<Vec<u8>> {
        let seq_completed = self.seq?;
        if self.received < self.frag_cnt {
            return None;
        }
        let total: usize = self.frags.iter().flatten().map(Vec::len).sum();
        let mut out = Vec::with_capacity(total + 1);
        out.push(self.key as u8);
        for f in self.frags.iter_mut() {
            if let Some(v) = f.take() {
                out.extend_from_slice(&v);
            }
        }
        self.seq = None;
        self.last_done = Some(seq_completed);
        self.repairs.clear();
        self.frames += 1;
        self.bytes += total as u64;
        self.last_frame_ms = now_ms;
        Some(out)
    }

    fn begin(&mut self, h: Header, now_ms: u64) {
        self.seq = Some(h.frame_seq);
        self.key = h.key;
        self.frag_cnt = h.frag_cnt;
        self.received = 0;
        self.started_ms = now_ms;
        self.frags.clear();
        self.frags.resize_with(h.frag_cnt as usize, || None);
        self.repairs.clear();
        self.repairs.resize_with(MAX_FEC_REPAIRS as usize, || None);
        // 录制端依赖这两项：MP4 时间轴（ts）与编码宽高（w/h，可能为 0 由 SPS 兜底）
        self.last_capture_ts_ms = h.capture_ts_ms;
        self.last_w = h.w;
        self.last_h = h.h;
    }

    /// 最近一帧的采集时间戳（ms）；没有帧时为 0
    pub fn last_capture_ts_ms(&self) -> u32 {
        self.last_capture_ts_ms
    }

    /// 最近一帧的采集宽高（发送端未填时为 (0, 0)，录制端应回退到 SPS 解析）
    pub fn last_dimensions(&self) -> (u16, u16) {
        (self.last_w, self.last_h)
    }

    fn store_repair(&mut self, h: &Header, payload: &[u8]) {
        let idx = (h.frag_idx - h.frag_cnt) as usize;
        if idx >= MAX_FEC_REPAIRS as usize || payload.len() < FEC_META_LEN {
            return;
        }
        let r_count = payload[1];
        if r_count == 0 || r_count > MAX_FEC_REPAIRS as u8 {
            return;
        }
        // 元信息里的组号必须与帧头 frag_idx 推导出的组号一致，否则视为损坏包
        if payload[0] as usize != idx {
            return;
        }
        let frame_len = u32::from_le_bytes([payload[2], payload[3], payload[4], payload[5]]);
        if frame_len == 0 || frame_len as usize > MAX_FRAME_BYTES {
            return;
        }
        if self.repairs.len() <= idx {
            self.repairs.resize_with(idx + 1, || None);
        }
        self.repairs[idx] = Some(Repair {
            frame_len,
            r_count,
            payload: payload[FEC_META_LEN..].to_vec(),
        });
    }

    /// 用 XOR 修复包重建缺失分片。
    ///
    /// 规则：每个分组（`i % r_count`）最多缺 1 片，且该组的修复包已到达。
    /// 因此 r=2 时可以同时恢复"两片落在不同组"的情况。
    fn try_recover(&mut self) -> bool {
        if self.frag_cnt == 0 || self.repairs.is_empty() {
            return false;
        }
        let frag_cnt = self.frag_cnt as usize;
        let missing: Vec<usize> = (0..frag_cnt).filter(|&i| self.frags[i].is_none()).collect();
        if missing.is_empty() || missing.len() > MAX_FEC_REPAIRS as usize {
            return false;
        }
        let Some(meta) = self.repairs.iter().flatten().next() else {
            return false;
        };
        let frame_len = meta.frame_len as usize;
        let rc = meta.r_count as usize;
        // 一致性校验：分片数必须与 frame_len 自洽（防伪造/损坏的修复包）
        if rc == 0
            || frag_cnt.saturating_sub(1) * FRAG_BYTES >= frame_len
            || frame_len > frag_cnt * FRAG_BYTES
        {
            return false;
        }
        // 同一组缺 2 片及以上时该组不可恢复
        let mut per_group = vec![0u8; rc];
        for &m in &missing {
            per_group[m % rc] += 1;
        }
        if per_group.iter().any(|&c| c > 1) {
            return false;
        }

        let mut recovered = 0usize;
        for &mi in &missing {
            let g = mi % rc;
            let Some(rep) = self.repairs.get(g).and_then(|r| r.as_ref()) else {
                continue; // 该组的修复包还没到
            };
            // 分片长度是确定的：除最后一片外都是 FRAG_BYTES
            let missing_len = if mi + 1 == frag_cnt {
                frame_len - (frag_cnt - 1) * FRAG_BYTES
            } else {
                FRAG_BYTES
            };
            if missing_len == 0 || missing_len > FRAG_BYTES || rep.payload.len() < missing_len {
                continue;
            }
            let mut acc = rep.payload.clone();
            let mut ok = true;
            // 分组是 i % rc：从组首（mi % rc）开始步进，否则会漏掉 mi 之前的同组分片
            for i in (g..frag_cnt).step_by(rc) {
                if i == mi {
                    continue;
                }
                let Some(f) = self.frags[i].as_ref() else {
                    ok = false;
                    break;
                };
                for (k, b) in f.iter().enumerate() {
                    if let Some(dst) = acc.get_mut(k) {
                        *dst ^= b;
                    }
                }
            }
            if !ok {
                continue;
            }
            acc.truncate(missing_len);
            self.frags[mi] = Some(acc);
            recovered += 1;
        }
        if recovered == 0 {
            return false;
        }
        self.received += recovered as u16;
        self.fec_recovered += recovered as u64;
        true
    }

    /// 周期调用（建议 50–100ms）：超时未收齐 → 丢整帧。
    pub fn poll(&mut self, now_ms: u64) {
        let Some(cur) = self.seq else { return };
        let limit = if self.key { WAIT_KEY_MS } else { WAIT_MS };
        if now_ms.saturating_sub(self.started_ms) < limit {
            return;
        }
        // 记下已判丢的序号：迟到的分片不得让它"复活"再拼一次
        self.last_done = Some(cur);
        self.lost += 1;
        self.need_keyframe = true;
        self.seq = None;
        self.frags.clear();
        self.repairs.clear();
        self.received = 0;
    }

    /// 取一次关键帧请求（内部限流 1 次/秒）
    pub fn take_keyframe_request(&mut self, now_ms: u64) -> bool {
        if !self.need_keyframe {
            return false;
        }
        if let Some(last) = self.last_req_ms {
            if now_ms.saturating_sub(last) < KEYFRAME_REQ_INTERVAL_MS {
                return false;
            }
        }
        self.last_req_ms = Some(now_ms);
        self.need_keyframe = false;
        true
    }

    /// 到达间隔抖动（ms），供 MediaFeedback 上报
    pub fn jitter_ms(&self) -> f32 {
        self.jitter
    }

    fn track_jitter(&mut self, now_ms: u64) {
        if self.last_msg_ms != 0 {
            let d = now_ms.saturating_sub(self.last_msg_ms) as f32;
            if self.avg_interval == 0.0 {
                self.avg_interval = d;
            } else {
                self.jitter = self.jitter * 0.9 + (d - self.avg_interval).abs() * 0.1;
                self.avg_interval = self.avg_interval * 0.9 + d * 0.1;
            }
        }
        self.last_msg_ms = now_ms;
    }
}

/// u32 序号回绕安全的新旧比较
fn is_newer(a: u32, b: u32) -> bool {
    a.wrapping_sub(b) as i32 > 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> u64 {
        0
    }

    #[test]
    fn fragment_and_reassemble_single() {
        let data = b"hello frame".to_vec();
        let msgs = fragment_frame(1, 100, false, 1920, 1080, &data);
        assert_eq!(msgs.len(), 1);
        assert!(is_media_frame(&msgs[0]));
        let mut r = MediaReassembler::new();
        let out = r.feed(&msgs[0], now()).expect("应重组完成");
        assert_eq!(out[0], 0);
        assert_eq!(&out[1..], &data[..]);
        assert_eq!(r.frames, 1);
    }

    #[test]
    fn fragment_multi_and_out_of_order() {
        let data: Vec<u8> = (0..(FRAG_BYTES * 3 + 17)).map(|i| (i % 251) as u8).collect();
        let msgs = fragment_frame(7, 0, true, 1280, 720, &data);
        assert_eq!(msgs.len(), 4);
        let mut r = MediaReassembler::new();
        // 乱序喂：3,1,0,2
        assert!(r.feed(&msgs[3], 1).is_none());
        assert!(r.feed(&msgs[1], 2).is_none());
        assert!(r.feed(&msgs[0], 3).is_none());
        let out = r.feed(&msgs[2], 4).expect("应重组完成");
        assert_eq!(out[0], 1);
        assert_eq!(&out[1..], &data[..]);
    }

    #[test]
    fn missing_frag_drops_whole_frame() {
        let data: Vec<u8> = vec![9u8; FRAG_BYTES * 2];
        let msgs = fragment_frame(10, 0, false, 1920, 1080, &data);
        let mut r = MediaReassembler::new();
        assert!(r.feed(&msgs[0], 1).is_none());
        // 下一帧到来 → 旧帧放弃
        let next = fragment_frame(11, 0, false, 1920, 1080, &data);
        assert!(r.feed(&next[0], 10).is_none());
        assert_eq!(r.lost, 1);
        assert!(r.take_keyframe_request(10));
        // 限流：1 秒内不重复请求（即使再次丢帧）
        let n2 = fragment_frame(12, 0, false, 1920, 1080, &data);
        assert!(r.feed(&n2[0], 600).is_none());
        let n3 = fragment_frame(13, 0, false, 1920, 1080, &data);
        assert!(r.feed(&n3[0], 700).is_none());
        assert!(!r.take_keyframe_request(800));
        assert!(r.take_keyframe_request(1100));
    }

    #[test]
    fn timeout_drops_frame() {
        let data: Vec<u8> = vec![1u8; FRAG_BYTES + 1];
        let msgs = fragment_frame(1, 0, false, 800, 600, &data);
        let mut r = MediaReassembler::new();
        assert!(r.feed(&msgs[0], 0).is_none());
        r.poll(199);
        assert_eq!(r.lost, 0);
        r.poll(201);
        assert_eq!(r.lost, 1);
        assert!(r.take_keyframe_request(201));
    }

    #[test]
    fn keyframe_gets_longer_wait() {
        let data: Vec<u8> = vec![1u8; FRAG_BYTES + 1];
        let msgs = fragment_frame(1, 0, true, 800, 600, &data);
        let mut r = MediaReassembler::new();
        assert!(r.feed(&msgs[0], 0).is_none());
        r.poll(400);
        assert_eq!(r.lost, 0, "关键帧 500ms 内不判丢");
        r.poll(501);
        assert_eq!(r.lost, 1);
    }

    #[test]
    fn late_old_fragment_ignored() {
        let d1 = vec![1u8; 10];
        let d2 = vec![2u8; 10];
        let mut r = MediaReassembler::new();
        let m2 = fragment_frame(2, 0, false, 10, 10, &d2);
        let m1 = fragment_frame(1, 0, false, 10, 10, &d1);
        assert!(r.feed(&m2[0], 1).is_some());
        assert!(r.feed(&m1[0], 2).is_none(), "旧帧迟到分片应忽略");
    }

    // ---------- FEC ----------

    fn keyframe_data(frags: usize) -> Vec<u8> {
        // 每个分片放可区分的字节，便于校验重建结果
        let mut v = vec![0u8; FRAG_BYTES * frags + 7];
        for (i, b) in v.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        v
    }

    #[test]
    fn fec_repair_count_thresholds() {
        assert_eq!(fec_repairs_for(1), 0);
        assert_eq!(fec_repairs_for(7), 0);
        assert_eq!(fec_repairs_for(8), 1);
        assert_eq!(fec_repairs_for(31), 1);
        assert_eq!(fec_repairs_for(32), 2);
    }

    #[test]
    fn non_key_frame_has_no_fec_packets() {
        let data = keyframe_data(9);
        let plain = fragment_frame(1, 0, false, 1920, 1080, &data);
        let with_fec = fragment_frame_with_fec(1, 0, false, 1920, 1080, &data);
        assert_eq!(plain.len(), with_fec.len(), "非关键帧不应追加修复包");
    }

    #[test]
    fn fec_recovers_single_missing_fragment() {
        let data = keyframe_data(9); // 10 个分片 → 1 个修复包
        let msgs = fragment_frame_with_fec(5, 0, true, 1920, 1080, &data);
        let frag_cnt = data.len().div_ceil(FRAG_BYTES);
        assert_eq!(msgs.len(), frag_cnt + 1, "应有 1 个修复包");

        let mut r = MediaReassembler::new();
        // 丢掉第 3 片，其余数据分片 + 修复包全部按序喂入
        for (i, m) in msgs.iter().enumerate() {
            if i == 3 {
                continue;
            }
            if let Some(frame) = r.feed(m, 1) {
                assert_eq!(frame[0], 1, "关键帧标记应保留");
                assert_eq!(&frame[1..], &data[..], "FEC 重建后内容应完全一致");
                assert_eq!(r.fec_recovered, 1);
                assert_eq!(r.lost, 0);
                return;
            }
        }
        panic!("应通过 FEC 完成整帧重组");
    }

    #[test]
    fn fec_recovers_two_losses_in_different_groups() {
        // r=2 时两组各有一个修复包：两片落在不同组可以同时恢复
        let data = keyframe_data(33); // 34 个分片 → 2 个修复包
        let msgs = fragment_frame_with_fec(9, 0, true, 1920, 1080, &data);
        let frag_cnt = data.len().div_ceil(FRAG_BYTES);
        assert_eq!(msgs.len(), frag_cnt + 2, "应有 2 个修复包");

        let mut r = MediaReassembler::new();
        for (i, m) in msgs.iter().enumerate() {
            // 丢 4（组 0）与 7（组 1）
            if i == 4 || i == 7 {
                continue;
            }
            if let Some(frame) = r.feed(m, 1) {
                assert_eq!(&frame[1..], &data[..], "跨组双丢包应完整重建");
                assert_eq!(r.fec_recovered, 2);
                assert_eq!(r.lost, 0);
                return;
            }
        }
        panic!("跨组双丢包应能通过 FEC 重建");
    }

    #[test]
    fn fec_gives_up_when_two_fragments_missing() {
        let data = keyframe_data(9);
        let msgs = fragment_frame_with_fec(6, 0, true, 1920, 1080, &data);
        let mut r = MediaReassembler::new();
        for (i, m) in msgs.iter().enumerate() {
            if i == 2 || i == 7 {
                continue;
            }
            assert!(r.feed(m, 1).is_none(), "缺 2 片时不应重组出帧");
        }
        assert_eq!(r.fec_recovered, 0);
    }

    #[test]
    fn fec_repair_before_data_is_ignored() {
        let data = keyframe_data(9);
        let msgs = fragment_frame_with_fec(7, 0, true, 1920, 1080, &data);
        let frag_cnt = data.len().div_ceil(FRAG_BYTES);
        let mut r = MediaReassembler::new();
        // 修复包先到（此时还没有当前帧）→ 忽略，不得 panic
        assert!(r.feed(&msgs[frag_cnt], 1).is_none());
        // 缺一片喂入其余数据分片 → 无法恢复
        for (i, m) in msgs.iter().take(frag_cnt).enumerate() {
            if i == 4 {
                continue;
            }
            assert!(r.feed(m, 2).is_none());
        }
        assert_eq!(r.fec_recovered, 0);
        assert_eq!(r.received + 1, r.frag_cnt);
    }

    #[test]
    fn fec_packets_are_ignored_by_legacy_parsers() {
        // 旧实现的判据是 frag_idx >= frag_cnt → 直接丢弃，不会崩、也不会误判
        let data = keyframe_data(9);
        let msgs = fragment_frame_with_fec(8, 0, true, 1920, 1080, &data);
        let frag_cnt = data.len().div_ceil(FRAG_BYTES);
        let repair = &msgs[frag_cnt];
        let frag_idx = u16::from_le_bytes([repair[6], repair[7]]);
        let cnt = u16::from_le_bytes([repair[8], repair[9]]);
        assert!(frag_idx >= cnt, "修复包的 frag_idx 必须越界，旧端才会忽略");
        assert_eq!(repair[1] & 0x0f & FLAG_FEC, FLAG_FEC);
    }

    #[test]
    fn reassembler_exposes_capture_ts_and_dimensions() {
        // 录制端靠这两个字段建 MP4 时间轴与 avc1 宽高（发送端 w/h 可能为 0）
        let data = b"frame".to_vec();
        let msgs = fragment_frame(3, 12345, true, 1920, 1080, &data);
        let mut r = MediaReassembler::new();
        assert_eq!(r.last_capture_ts_ms(), 0, "未收帧前应为 0");
        let out = r.feed(&msgs[0], 1).expect("应重组完成");
        assert_eq!(out[0], 1);
        assert_eq!(r.last_capture_ts_ms(), 12345);
        assert_eq!(r.last_dimensions(), (1920, 1080));
    }
}
