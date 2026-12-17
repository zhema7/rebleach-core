// rebleach-recorder：只读录制端（Phase 2 的第三个控制端）
//
// 行为：
// - 用 `--ticket`（服务端签发的 `mode:"record"` 一次性票据）升级 `/ws?ticket=…`；
//   被控端收到 `Incoming{viewer:true}` 后只在 WS 上推 RBF1 媒体帧，**不建 WebRTC**。
// - 本端没有任何输入/控制消息的发送路径（上行只有 hello/ping/request_keyframe）。
// - 断线重连：票据一次性，一旦进入过会话就必须重新拉票，因此断开后本端封段退出。
// - 视频 H.264 直接封 MP4（不转码，**MP4 内只有视频轨**）；音频单独成文件
//   （RBF1 的 48k/2ch s16le：有 opus feature → Ogg Opus，否则原样 WAV），支持分段。
// - 录制在独立线程：磁盘慢/写失败只丢帧并计数，不影响主会话；
//   （建立连接阶段的瞬时错误仍按 2/4/8/16/30/60s 退避重试。）
//
// 用法：
//   rebleach-recorder --server ws://127.0.0.1:8088/ws --target 123456 \
//       --ticket "<mode:record 的 ticket>" --out ./recordings \
//       [--segment-secs 300] [--segment-mb 0] [--id recorder-1] \
//       [--key-file <path>] [--stun host:port] [--turn user:pass@host:port]
#![cfg_attr(not(feature = "desktop"), allow(dead_code))]

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Result, anyhow, bail};
use rebleach_client::protocol::Role;
use rebleach_client::recorder::{RecordConfig, Recorder};
use rebleach_client::session::{self, SessionConfig, ViewerEvent, ViewerSink};
use tracing::{error, info, warn};

struct Args {
    server: String,
    id: String,
    target: Option<String>,
    ticket: Option<String>,
    out_dir: PathBuf,
    segment_secs: u64,
    segment_mb: u64,
    key_file: Option<PathBuf>,
    stun: Vec<String>,
    turn: Vec<String>,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            server: "ws://127.0.0.1:8088/ws".into(),
            id: "recorder".into(),
            target: None,
            ticket: None,
            out_dir: PathBuf::from("recordings"),
            segment_secs: 300,
            segment_mb: 0,
            key_file: None,
            stun: Vec::new(),
            turn: Vec::new(),
        }
    }
}

fn print_help() {
    println!(
        "rebleach-recorder — 只读录制端（不发送任何输入/控制）\n\
         \n\
         参数：\n\
           --server <ws://...>       信令服务器（默认 ws://127.0.0.1:8088/ws）\n\
           --target <device-id>      被控端设备 ID（必填）\n\
           --ticket <token>          服务端签发的 mode:record 一次性票据（?ticket= 升级 /ws）\n\
           --out <dir>               录制输出目录（默认 ./recordings）\n\
                                     产物：rec-*.mp4（仅视频轨）+ rec-*.wav/.ogg（音频）\n\
           --segment-secs <n>        单段最长秒数，0=不按时间切（默认 300）\n\
           --segment-mb <n>          单段最大 MB，0=2GiB 上限（默认 0）\n\
           --id <device-id>          录制端自身设备 ID（默认 recorder）\n\
           --key-file <path>         设备身份密钥文件（默认 %APPDATA%/rebleach/identity.json）\n\
           --stun <host:port[,..]>   STUN（留空用内置默认）\n\
           --turn <user:pass@host:port[,..]>  TURN（留空用服务端临时凭据）\n\
           -h, --help                显示本帮助\n"
    );
}

fn take_value(
    argv: &[String],
    i: &mut usize,
    key: &str,
    inline: Option<String>,
) -> Result<String> {
    if let Some(v) = inline {
        return Ok(v);
    }
    *i += 1;
    argv.get(*i)
        .cloned()
        .ok_or_else(|| anyhow!("参数 {key} 缺少取值"))
}

fn split_list(s: &str) -> Vec<String> {
    s.split(',')
        .map(str::trim)
        .filter(|x| !x.is_empty())
        .map(str::to_string)
        .collect()
}

fn parse_args() -> Result<Args> {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let mut a = Args::default();
    let mut i = 0usize;
    while i < argv.len() {
        let raw = argv[i].clone();
        let (key, inline) = match raw.split_once('=') {
            Some((k, v)) => (k.to_string(), Some(v.to_string())),
            None => (raw.clone(), None),
        };
        match key.as_str() {
            "--server" => a.server = take_value(&argv, &mut i, &key, inline)?,
            "--id" => a.id = take_value(&argv, &mut i, &key, inline)?,
            "--target" | "--device" => {
                a.target = Some(take_value(&argv, &mut i, &key, inline)?)
            }
            "--ticket" | "--auth" => a.ticket = Some(take_value(&argv, &mut i, &key, inline)?),
            "--out" | "--out-dir" => {
                a.out_dir = PathBuf::from(take_value(&argv, &mut i, &key, inline)?)
            }
            "--segment-secs" => {
                a.segment_secs = take_value(&argv, &mut i, &key, inline)?
                    .parse()
                    .map_err(|e| anyhow!("--segment-secs 不是数字: {e}"))?
            }
            "--segment-mb" => {
                a.segment_mb = take_value(&argv, &mut i, &key, inline)?
                    .parse()
                    .map_err(|e| anyhow!("--segment-mb 不是数字: {e}"))?
            }
            "--key-file" => {
                a.key_file = Some(PathBuf::from(take_value(&argv, &mut i, &key, inline)?))
            }
            "--stun" => a.stun.extend(split_list(&take_value(&argv, &mut i, &key, inline)?)),
            "--turn" => a.turn.extend(split_list(&take_value(&argv, &mut i, &key, inline)?)),
            "-h" | "--help" => {
                print_help();
                std::process::exit(0);
            }
            other => bail!("未知参数: {other}（--help 查看用法）"),
        }
        i += 1;
    }
    if a.target.is_none() {
        bail!("缺少 --target（被控端设备 ID）");
    }
    Ok(a)
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .init();

    let args = parse_args()?;
    let target = args.target.clone().unwrap_or_default();
    if args.ticket.is_none() {
        warn!("未提供 --ticket：仅适用于被控端允许免 ticket 接入的部署（服务端可能拒绝）");
    }

    // 录制线程独立于会话：启动失败直接退出（录制端本来就是可选旁路）
    let rec = Arc::new(Recorder::start(RecordConfig {
        out_dir: args.out_dir.clone(),
        segment_secs: args.segment_secs,
        segment_bytes: args.segment_mb.saturating_mul(1024 * 1024),
        queue_depth: 8,
    })?);
    info!(
        "⏺️ 录制端启动：target={target} out={} segment={}s",
        args.out_dir.display(),
        args.segment_secs
    );

    let sink: ViewerSink = {
        let rec = rec.clone();
        Arc::new(move |ev: ViewerEvent| match ev {
            ViewerEvent::Video { key, ts_ms, data } => rec.video(key, ts_ms, data),
            ViewerEvent::Audio {
                rate,
                channels,
                data,
            } => rec.audio_pcm(rate, channels, data),
            ViewerEvent::Status(s) => {
                info!("{s}");
                rec.audit("status", s);
            }
            ViewerEvent::Ended(reason) => {
                info!("🔚 会话结束: {reason}");
                rec.audit("session_end", reason);
            }
        })
    };

    let mut ice_servers: Vec<String> = Vec::new();
    ice_servers.extend(args.stun.iter().cloned());
    ice_servers.extend(args.turn.iter().cloned());
    let cfg = SessionConfig {
        server: args.server.clone(),
        id: args.id.clone(),
        role: Role::Controller,
        peer: args.target.clone(),
        // 采集帧率由被控端决定；录制端不参与
        fps: 0,
        ice_servers,
        key_file: args.key_file.clone(),
        // ticket 走既有的 Connect.auth 字段（服务端据此识别 mode=record）
        auth: args.ticket.clone(),
    };

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let rec_ctrlc = rec.clone();
    rt.block_on(async move {
        // record 模式不解码，不回填 MediaFeedback（服务端也会拒绝该消息）
        let mut task = tokio::spawn(async move { session::run_viewer_with(cfg, sink, false).await });
        let interrupted = tokio::select! {
            joined = &mut task => {
                match joined {
                    Ok(Ok(())) => info!("只读会话正常结束"),
                    Ok(Err(e)) => error!("只读会话失败: {e:#}"),
                    Err(e) => error!("只读会话任务异常: {e}"),
                }
                false
            }
            _ = tokio::signal::ctrl_c() => {
                info!("收到 Ctrl-C，停止会话并收尾录制");
                true
            }
        };
        if interrupted {
            // 先停会话任务再收尾：避免 MP4 写完 moov / WAV 回填完头之后还有帧插入
            task.abort();
            let _ = task.await;
            // 显式封段（WAV 头回填、mdat+moov 收尾都在写盘线程里完成）
            rec_ctrlc.session_end();
        }
    });

    let stats = rec.finish();
    use std::sync::atomic::Ordering;
    info!(
        "📊 录制汇总：收到 {} 帧，写入 {} 帧，丢 {} 帧，音频 {} 包，{} 字节，{} 段，错误 {} 次",
        stats.frames_in.load(Ordering::Relaxed),
        stats.frames_written.load(Ordering::Relaxed),
        stats.frames_dropped.load(Ordering::Relaxed),
        stats.audio_packets.load(Ordering::Relaxed),
        stats.bytes_written.load(Ordering::Relaxed),
        stats.segments.load(Ordering::Relaxed),
        stats.errors.load(Ordering::Relaxed),
    );
    Ok(())
}
