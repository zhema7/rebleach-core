//! 本地 mock 端到端：模拟服务端 `/ws`（`?ticket=` 升级 + RBF1 扇出），
//! 验证 Web 查看端的接收链路能把帧**原样**解出来并封成 MP4。
//!
//! 覆盖点（对应 `docs/Phase2-WebViewer-协议.md`）：
//! - `?ticket=` 升级，不注册、不发 SDP；
//! - `viewer_joined` / `viewer_payload` 文本帧解析；
//! - RBF1 22 字节头（大端 seq/ts/宽高）与 `FLAG_MORE` 分片重组；
//! - 重组后的 Annex-B 访问单元字节级一致（浏览器 `VideoDecoder` 拿到的就是这些字节）；
//! - 录制端把三帧封进 MP4（SPS 进 avcC、切片按 4 字节长度前缀进 mdat）。
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use rebleach_client::protocol::Role;
use rebleach_client::rbf1::{FLAG_KEY, FLAG_MORE, HEADER_LEN, KIND_VIDEO};
use rebleach_client::recorder::{RecordConfig, Recorder};
use rebleach_client::session::{self, SessionConfig, ViewerEvent, ViewerSink};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

/// 最小可解析的 SPS（baseline + frame_mbs_only），与服务端 mock 用的一致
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
            self.u1(1);
            self.u(v + 1 - (1 << (n - 1)), n - 1);
        }
    }
    let mut w = Bw { bits: Vec::new() };
    w.u(66, 8);
    w.u(0, 8);
    w.u(31, 8);
    w.ue(0);
    w.ue(0);
    w.ue(0);
    w.ue(1);
    w.u1(0);
    let pad_h = height.div_ceil(16) * 16;
    let crop_bottom = (pad_h - height) / 2;
    w.ue(width / 16 - 1);
    w.ue(pad_h / 16 - 1);
    w.u1(1);
    w.u1(1);
    if crop_bottom > 0 {
        w.u1(1);
        w.ue(0);
        w.ue(0);
        w.ue(0);
        w.ue(crop_bottom);
    } else {
        w.u1(0);
    }
    w.u1(0);
    w.u1(1);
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

fn annexb(nals: &[&[u8]]) -> Vec<u8> {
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

/// 造一帧 Annex-B：关键帧内联 SPS/PPS（契约 §6 要求）
fn make_au(key: bool, tag: u8, len: usize) -> Vec<u8> {
    let sps = make_sps(640, 360);
    let pps = [0x68u8, 0xce, 0x3c, 0x80];
    let mut slice = vec![if key { 0x65u8 } else { 0x41u8 }];
    slice.extend((0..len).map(|i| (i as u8).wrapping_mul(7).wrapping_add(tag)));
    if key {
        annexb(&[&sps, &pps, &slice])
    } else {
        annexb(&[&slice])
    }
}

/// 手工拼一条 RBF1 帧（模拟服务端/被控端的线上格式）
fn rbf1(seq: u32, key: bool, more: bool, ts: u64, w: u16, h: u16, payload: &[u8]) -> Vec<u8> {
    let mut flags = 0u8;
    if key {
        flags |= FLAG_KEY;
    }
    if more {
        flags |= FLAG_MORE;
    }
    let mut v = Vec::with_capacity(HEADER_LEN + payload.len());
    v.extend_from_slice(b"RBF1");
    v.push(KIND_VIDEO);
    v.push(flags);
    v.extend_from_slice(&seq.to_be_bytes());
    v.extend_from_slice(&ts.to_be_bytes());
    v.extend_from_slice(&w.to_be_bytes());
    v.extend_from_slice(&h.to_be_bytes());
    v.extend_from_slice(payload);
    v
}

/// 通用 RBF1 帧（视频/音频共用头）
fn rbf1_kind(kind: u8, seq: u32, w: u16, h: u16, payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(HEADER_LEN + payload.len());
    v.extend_from_slice(b"RBF1");
    v.push(kind);
    v.push(0);
    v.extend_from_slice(&seq.to_be_bytes());
    v.extend_from_slice(&1000u64.to_be_bytes());
    v.extend_from_slice(&w.to_be_bytes());
    v.extend_from_slice(&h.to_be_bytes());
    v.extend_from_slice(payload);
    v
}

/// 从 MP4 的 mdat 里按顺序取出所有 NAL（每个 NAL 前是 4 字节长度前缀）。
///
/// 录制端把每个 NAL 都写成带长度前缀的记录（SPS/PPS 同时进 avcC），
/// 因此这里得到的是**完整且有序**的 NAL 序列，可逐字节比对。
fn mdat_nals(mp4: &[u8]) -> Vec<Vec<u8>> {
    let mut i = 0usize;
    while i + 8 <= mp4.len() {
        let size = u32::from_be_bytes([mp4[i], mp4[i + 1], mp4[i + 2], mp4[i + 3]]) as usize;
        let kind = &mp4[i + 4..i + 8];
        if kind == b"mdat" {
            let end = i + size;
            let mut out = Vec::new();
            let mut p = i + 8;
            while p + 4 <= end {
                let n =
                    u32::from_be_bytes([mp4[p], mp4[p + 1], mp4[p + 2], mp4[p + 3]]) as usize;
                p += 4;
                if p + n > end {
                    break;
                }
                out.push(mp4[p..p + n].to_vec());
                p += n;
            }
            return out;
        }
        if size < 8 {
            break;
        }
        i += size;
    }
    Vec::new()
}

/// 把 Annex-B 访问单元拆成 NAL 列表
fn split_nals(au: &[u8]) -> Vec<Vec<u8>> {
    let mut starts: Vec<(usize, usize)> = Vec::new();
    let mut i = 0usize;
    while i + 3 <= au.len() {
        if au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 1 {
            starts.push((i, i + 3));
            i += 3;
        } else if i + 4 <= au.len() && au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 0 && au[i + 3] == 1
        {
            starts.push((i, i + 4));
            i += 4;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(starts.len());
    for (idx, (_, body)) in starts.iter().enumerate() {
        let end = starts.get(idx + 1).map(|(s, _)| *s).unwrap_or(au.len());
        if *body < end {
            out.push(au[*body..end].to_vec());
        }
    }
    if out.is_empty() {
        out.push(au.to_vec());
    }
    out
}

fn tmp_dir(tag: &str) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!(
        "rbviewer-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis()
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

#[tokio::test]
async fn mock_ws_viewer_reassembles_rbf1_and_muxes_mp4() {
    // 三帧：第一帧关键帧且被拆成两片；后两帧单片
    let f0 = make_au(true, 1, 6000);
    let f1 = make_au(false, 2, 3000);
    let f2 = make_au(false, 3, 1200);
    // 分片用独立所有权（spawn 的 future 必须 'static）
    let f0a = f0[..2048].to_vec();
    let f0b = f0[2048..].to_vec();

    // 两帧音频：s16le 交织，20ms @48k 双声道 = 960*2*2 = 3840 字节
    let audio: Vec<Vec<u8>> = (0..2u8)
        .map(|i| {
            (0..1920u32)
                .flat_map(|n| ((n as i16).wrapping_mul(13).wrapping_add(i as i16)).to_le_bytes())
                .collect::<Vec<u8>>()
        })
        .collect();
    assert_eq!(audio[0].len(), 3840);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let expected = vec![f0.clone(), f1.clone(), f2.clone()];
    let server = tokio::spawn({
        let expected = expected.clone();
        let audio = audio.clone();
        async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            // 1) 必须先收到 hello（viewer 不注册、不发 SDP）
            let hello = ws.next().await.unwrap().unwrap().into_text().unwrap();
            assert!(
                hello.contains("\"t\":\"hello\""),
                "首个上行消息应是 hello: {hello}"
            );
            assert!(
                !hello.contains("record"),
                "record 模式不应声明 feedback/能力越界: {hello}"
            );
            // 2) viewer_joined（服务端回执）
            ws.send(Message::Text(
                r#"{"type":"viewer_joined","viewer":"v1","session_id":"s1","device_id":"dev-1","mode":"record","agent_online":true}"#
                    .into(),
            ))
            .await
            .unwrap();
            // 3) 三帧媒体，第一帧两片（同 seq + MORE=1）
            ws.send(Message::Binary(
                rbf1(0, true, true, 1000, 640, 360, &f0a).into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Binary(
                rbf1(0, true, false, 1000, 640, 360, &f0b).into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Binary(
                rbf1(1, false, false, 1033, 640, 360, &expected[1]).into(),
            ))
            .await
            .unwrap();
            // 4) 一条 viewer_payload 控制消息（stats），不该打断媒体
            ws.send(Message::Text(
                r#"{"type":"viewer_payload","viewer":"","payload":"{\"t\":\"stats\",\"fps\":30.0,\"kbps\":1500.0,\"buffered\":0}"}"#
                    .into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Binary(
                rbf1(2, false, false, 1066, 640, 360, &expected[2]).into(),
            ))
            .await
            .unwrap();
            // 5) 两帧 RBF1 音频（kind=1，48kHz 2ch，20ms=3840B，seq 独立从 0 开始）
            for (i, pcm) in audio.iter().enumerate() {
                ws.send(Message::Binary(
                    rbf1_kind(1, i as u32, 48000, 2, pcm).into(),
                ))
                .await
                .unwrap();
            }
            // 6) 留出时间让客户端收帧与录制线程落盘，然后断开
            tokio::time::sleep(Duration::from_millis(400)).await;
            let _ = ws.close(None).await;
        }
    });

    let out = tmp_dir("e2e");
    let rec = Arc::new(
        Recorder::start(RecordConfig {
            out_dir: out.clone(),
            segment_secs: 0,
            segment_bytes: 0,
            queue_depth: 8,
        })
        .expect("录制器启动"),
    );
    let rec_sink = rec.clone();
    let seen = Arc::new(std::sync::Mutex::new(Vec::<Vec<u8>>::new()));
    let seen_sink = seen.clone();
    let seen_audio = Arc::new(std::sync::Mutex::new(Vec::<(u16, u16, Vec<u8>)>::new()));
    let seen_audio_sink = seen_audio.clone();
    let sink: ViewerSink = Arc::new(move |ev: ViewerEvent| match ev {
        ViewerEvent::Video { key, ts_ms, data } => {
            seen_sink.lock().unwrap().push(data.clone());
            rec_sink.video(key, ts_ms, data);
        }
        ViewerEvent::Audio {
            rate,
            channels,
            data,
        } => {
            seen_audio_sink.lock().unwrap().push((rate, channels, data.clone()));
            rec_sink.audio_pcm(rate, channels, data);
        }
        ViewerEvent::Status(_) => {}
        ViewerEvent::Ended(_) => rec_sink.session_end(),
    });

    let cfg = SessionConfig {
        server: format!("ws://{addr}/ws"),
        id: "recorder-e2e".into(),
        role: Role::Controller,
        peer: Some("dev-1".into()),
        fps: 30,
        ice_servers: Vec::new(),
        key_file: None,
        auth: Some("mock-ticket".into()),
    };
    session::run_viewer_with(cfg, sink, false)
        .await
        .expect("只读会话应正常收尾（票据一次性 → Ended 后返回）");
    server.await.unwrap();

    // —— 1) 重组后的访问单元与发送端字节级一致（Web 页面拿到的正是这些字节）——
    let got = seen.lock().unwrap().clone();
    assert_eq!(got.len(), 3, "应收到 3 帧，实际 {}", got.len());
    assert_eq!(got, expected, "分片重组结果必须与发送端完全一致");
    assert!(
        got[0].windows(4).any(|w| w == [0, 0, 0, 1]),
        "关键帧应内联 SPS/PPS（Annex-B 起始码）"
    );

    // —— 2) 录制端封成的 MP4 结构 ——
    let stats = rec.finish();
    assert_eq!(
        stats.frames_written.load(Ordering::Relaxed),
        3,
        "三帧都应写进 MP4"
    );
    assert!(stats.segments.load(Ordering::Relaxed) >= 1);
    let mp4_path = std::fs::read_dir(&out)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.extension().and_then(|x| x.to_str()) == Some("mp4"))
        .expect("应生成 mp4");
    let mp4 = std::fs::read(&mp4_path).unwrap();
    assert_eq!(&mp4[4..8], b"ftyp", "MP4 必须以 ftyp 开头");
    assert!(mp4.windows(4).any(|w| w == b"avc1"), "缺少 avc1 样本描述");
    assert!(mp4.windows(4).any(|w| w == b"avcC"), "缺少 avcC 配置（SPS/PPS）");
    assert!(mp4.windows(4).any(|w| w == b"moov"), "缺少 moov");
    let nals = mdat_nals(&mp4);
    let mut want: Vec<Vec<u8>> = Vec::new();
    for au in &expected {
        want.extend(split_nals(au));
    }
    assert_eq!(
        nals.len(),
        want.len(),
        "mdat 里的 NAL 数量应与发送端一致（SPS/PPS 随关键帧内联）"
    );
    for (i, (got, exp)) in nals.iter().zip(want.iter()).enumerate() {
        assert_eq!(got, exp, "第 {i} 个 NAL 应逐字节一致");
    }

    // —— 3) RBF1 音频：重组一致 + WAV 头按帧头格式 ——
    let got_audio = seen_audio.lock().unwrap().clone();
    assert_eq!(got_audio.len(), 2, "应收到 2 帧音频");
    for (i, (rate, ch, data)) in got_audio.iter().enumerate() {
        assert_eq!((*rate, *ch), (48000, 2), "音频帧头应带采样率与声道数");
        assert_eq!(data, &audio[i], "音频负载必须逐字节一致");
        assert_eq!(data.len(), 3840, "20ms @48k 2ch = 3840 字节");
    }
    assert_eq!(
        stats.audio_packets.load(Ordering::Relaxed),
        2,
        "两帧音频都应落盘"
    );
    // 无 opus feature 时按契约写 WAV(s16le)
    let wav_path = std::fs::read_dir(&out)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.extension().and_then(|x| x.to_str()) == Some("wav"));
    if let Some(p) = wav_path {
        let wav = std::fs::read(&p).unwrap();
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[12..16], b"fmt ");
        assert_eq!(u16::from_le_bytes([wav[22], wav[23]]), 2, "声道数");
        assert_eq!(
            u32::from_le_bytes([wav[24], wav[25], wav[26], wav[27]]),
            48_000,
            "采样率"
        );
        assert_eq!(u16::from_le_bytes([wav[34], wav[35]]), 16, "位深");
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(
            u32::from_le_bytes([wav[40], wav[41], wav[42], wav[43]]) as usize,
            2 * 3840,
            "data 长度应为两帧之和"
        );
    } else {
        // 启用了 opus feature 的构建写 .ogg，此处只校验存在性
        let ogg = std::fs::read_dir(&out)
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| e.path().extension().and_then(|x| x.to_str()) == Some("ogg"));
        assert!(ogg, "应有音轨产物（wav 或 ogg）");
    }

    // 清理
    let _ = std::fs::remove_dir_all(&out);
}
