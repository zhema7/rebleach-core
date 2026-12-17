// 系统声音采集（Windows：WASAPI loopback；其它平台：明确不支持）
//
// 为什么要自己写 loopback 而不是用 cpal：
// - cpal 的输入设备枚举只暴露麦克风，拿不到"正在播放的混音"；
// - 系统声音必须用 `AUDCLNT_STREAMFLAGS_LOOPBACK` 打开**渲染设备**的共享模式流。
//
// 降级链（按顺序尝试，任一失败都会给出可读原因，会话继续无音频而不是整体失败）：
// 1. 默认渲染设备 + 设备混音格式（`GetMixFormat`，通常是 48kHz 立体声 f32）
// 2. 默认渲染设备 + 自建 16bit PCM 格式（设备拒绝混音格式时，如 `AUDCLNT_E_UNSUPPORTED_FORMAT`）
// 3. 其它渲染设备（默认设备被独占：`AUDCLNT_E_DEVICE_IN_USE` / `AUDCLNT_E_EXCLUSIVE_MODE_ONLY`）
// 4. 全部失败 → 返回错误，上层关闭音频并记录原因（无音频设备 / 服务未运行 / 独占模式）
//
// 采样率不匹配由调用方（audio.rs）重采样到编解码率的，本模块只负责吐出 i16 交织样本，
// 并如实报告设备原生格式。
use anyhow::Result;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureFormat {
    pub sample_rate: u32,
    pub channels: u16,
}

/// 当前平台是否支持系统声音采集
pub fn supported() -> bool {
    cfg!(windows)
}

// ============================================================
// Windows：WASAPI loopback
// ============================================================
#[cfg(windows)]
mod imp {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use anyhow::{Context, Result, anyhow};
    use tracing::{info, warn};
    use windows::Win32::Media::Audio::{
        AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
        AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE, IAudioCaptureClient, IAudioClient,
        IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX, eConsole, eRender,
    };
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
    };

    use super::CaptureFormat;

    /// AUDCLNT_STREAMFLAGS_LOOPBACK（audioclient.h）
    const STREAMFLAGS_LOOPBACK: u32 = 0x0002_0000;
    /// DEVICE_STATE_ACTIVE（mmdeviceapi.h）
    const DEVICE_STATE_ACTIVE: u32 = 0x1;
    /// AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY
    const BUFFLAG_DISCONTINUITY: u32 = 0x1;
    /// AUDCLNT_BUFFERFLAGS_SILENT
    const BUFFLAG_SILENT: u32 = 0x2;
    /// WAVE_FORMAT_*（mmreg.h）
    const WAVE_FORMAT_PCM: u16 = 1;
    const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
    const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
    /// 单次 Initialize 请求的缓冲时长（100ns）：200ms，给回采留足重采样余量
    const BUFFER_DURATION_HNS: i64 = 2_000_000;

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum SampleKind {
        I16,
        F32,
        I32,
    }

    impl SampleKind {
        fn bytes(self) -> usize {
            match self {
                SampleKind::I16 => 2,
                _ => 4,
            }
        }
    }

    pub struct LoopbackCapture {
        stop: Arc<AtomicBool>,
        join: Option<std::thread::JoinHandle<()>>,
        label: String,
        format: CaptureFormat,
    }

    impl LoopbackCapture {
        pub fn label(&self) -> &str {
            &self.label
        }

        pub fn format(&self) -> CaptureFormat {
            self.format
        }
    }

    impl Drop for LoopbackCapture {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(j) = self.join.take() {
                // 采集线程每 10ms 检查一次停止标志，join 不会长时间阻塞
                let _ = j.join();
            }
        }
    }

    /// 启动 loopback 采集。`sink` 在采集线程里被调用（不要在里做阻塞操作）。
    pub fn start<F>(mut sink: F) -> Result<LoopbackCapture>
    where
        F: FnMut(&[i16], CaptureFormat) + Send + 'static,
    {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(String, CaptureFormat)>>();
        let join = std::thread::Builder::new()
            .name("rebleach-loopback".into())
            .spawn(move || {
                let mut sink = sink;
                let token = ComToken::init();
                match open_capture() {
                    Ok(opened) => {
                        let label = opened.label.clone();
                        let format = opened.format;
                        let _ = ready_tx.send(Ok((label, format)));
                        if let Err(e) = opened.run(&stop_thread, &mut sink) {
                            warn!("🔈 系统声音采集中断: {e:#}");
                        }
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                    }
                }
                drop(token);
            })
            .context("创建 loopback 采集线程失败")?;

        match ready_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok((label, format))) => {
                info!(
                    "🔈 系统声音采集已启动: {label}（{}Hz {}ch）",
                    format.sample_rate, format.channels
                );
                Ok(LoopbackCapture {
                    stop,
                    join: Some(join),
                    label,
                    format,
                })
            }
            Ok(Err(e)) => {
                let _ = join.join();
                Err(e)
            }
            Err(_) => {
                // 打开设备超时：让线程自己退出，句柄丢弃即可（守护线程）
                stop.store(true, Ordering::Relaxed);
                Err(anyhow!("打开系统声音设备超时（音频服务未响应）"))
            }
        }
    }

    struct ComToken {
        ok: bool,
    }

    impl ComToken {
        fn init() -> Self {
            // RPC_E_CHANGED_MODE 表示线程已初始化过（其它套间），COM 仍可用
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            let ok = hr.is_ok() || hr.0 as u32 == 0x8001_0106;
            Self { ok }
        }
    }

    impl Drop for ComToken {
        fn drop(&mut self) {
            if self.ok {
                unsafe { CoUninitialize() };
            }
        }
    }

    /// HRESULT → 可读原因（音频相关错误码见 audioclient.h）
    fn audio_error_text(code: u32) -> &'static str {
        match code {
            0x8889_0004 => "音频设备已被移除或失效",
            0x8889_0008 => "设备不支持请求的格式",
            0x8889_000A => "设备被独占模式占用",
            0x8889_000B => "设备仅支持独占模式",
            0x8889_000C => "创建音频端点失败",
            0x8889_0010 => "Windows 音频服务未运行",
            0x8007_0490 => "未找到音频设备",
            _ => "未知音频错误",
        }
    }

    fn classify(e: &windows::core::Error) -> String {
        let code = e.code().0 as u32;
        format!("{}（0x{code:08X}）", audio_error_text(code))
    }

    struct Opened {
        client: IAudioClient,
        capture: IAudioCaptureClient,
        format: CaptureFormat,
        kind: SampleKind,
        label: String,
    }

    impl Opened {
        fn run<F>(&self, stop: &AtomicBool, sink: &mut F) -> Result<()>
        where
            F: FnMut(&[i16], CaptureFormat),
        {
            unsafe { self.client.Start() }.context("启动系统声音采集失败")?;
            let mut discontinuity_logged = false;
            let mut silent_logged = false;
            while !stop.load(Ordering::Relaxed) {
                let available: u32 = match unsafe { self.capture.GetNextPacketSize() } {
                    Ok(v) => v,
                    Err(e) => return Err(anyhow!("GetNextPacketSize 失败: {}", classify(&e))),
                };
                if available == 0 {
                    // loopback 无数据时 WASAPI 不会阻塞，按 10ms 轮询（CPU 占用可忽略）
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
                loop {
                    let mut data: *mut u8 = std::ptr::null_mut();
                    let mut frames: u32 = 0;
                    let mut flags: u32 = 0;
                    if let Err(e) = unsafe {
                        self.capture
                            .GetBuffer(&mut data, &mut frames, &mut flags, None, None)
                    } {
                        return Err(anyhow!("GetBuffer 失败: {}", classify(&e)));
                    }
                    if frames == 0 {
                        let _ = unsafe { self.capture.ReleaseBuffer(0) };
                        break;
                    }
                    let samples = frames as usize * self.format.channels as usize;
                    let mut buf = Vec::with_capacity(samples);
                    if flags & BUFFLAG_SILENT != 0 || data.is_null() {
                        // 静音包：补零而不是跳过，否则播放端时间轴会漂移
                        buf.resize(samples, 0);
                        if !silent_logged {
                            info!("🔈 系统声音当前为静音（等待播放产生声音）");
                            silent_logged = true;
                        }
                    } else {
                        unsafe { convert_into(data, samples, self.kind, &mut buf) };
                        silent_logged = false;
                    }
                    if flags & BUFFLAG_DISCONTINUITY != 0 && !discontinuity_logged {
                        warn!("🔈 检测到音频数据断点（设备切换或格式重建），已自动续采");
                        discontinuity_logged = true;
                    }
                    // 必须先还缓冲再回调：回调里可能耗时（重采样/编码）
                    if let Err(e) = unsafe { self.capture.ReleaseBuffer(frames) } {
                        return Err(anyhow!("ReleaseBuffer 失败: {}", classify(&e)));
                    }
                    sink(&buf, self.format);
                    let more: u32 = match unsafe { self.capture.GetNextPacketSize() } {
                        Ok(v) => v,
                        Err(e) => return Err(anyhow!("GetNextPacketSize 失败: {}", classify(&e))),
                    };
                    if more == 0 {
                        break;
                    }
                }
            }
            let _ = unsafe { self.client.Stop() };
            Ok(())
        }
    }

    unsafe fn convert_into(data: *const u8, samples: usize, kind: SampleKind, out: &mut Vec<i16>) {
        match kind {
            SampleKind::I16 => {
                let s = unsafe { std::slice::from_raw_parts(data as *const i16, samples) };
                out.extend_from_slice(s);
            }
            SampleKind::F32 => {
                let s = unsafe { std::slice::from_raw_parts(data as *const f32, samples) };
                out.extend(s.iter().map(|v| {
                    let v = v.clamp(-1.0, 1.0);
                    (v * i16::MAX as f32) as i16
                }));
            }
            SampleKind::I32 => {
                // 32bit PCM 是左对齐的，右移 16 位得到 i16 满量程
                let s = unsafe { std::slice::from_raw_parts(data as *const i32, samples) };
                out.extend(s.iter().map(|v| (v >> 16) as i16));
            }
        }
    }

    /// 解析 WAVEFORMATEX（含 EXTENSIBLE 的 SubFormat）
    unsafe fn read_format(p: *const WAVEFORMATEX) -> (u32, u16, u16, u16) {
        let w = unsafe { &*p };
        let mut tag = w.wFormatTag;
        if tag == WAVE_FORMAT_EXTENSIBLE {
            // WAVEFORMATEXTENSIBLE = WAVEFORMATEX(18) + validBits(2) + channelMask(4) + SubFormat(16)
            // SubFormat 是 GUID，其前 2 字节就是 KSDATAFORMAT_SUBTYPE 的低 16 位（1=PCM，3=Float）
            let base = p as *const u8;
            let lo = unsafe { *base.add(24) } as u16;
            let hi = unsafe { *base.add(25) } as u16;
            tag = lo | (hi << 8);
        }
        (
            w.nSamplesPerSec,
            w.nChannels,
            w.wBitsPerSample,
            tag,
        )
    }

    fn open_capture() -> Result<Opened> {
        unsafe {
            let enumerator: IMMDeviceEnumerator = CoCreateInstance(
                &MMDeviceEnumerator,
                None::<&windows::core::IUnknown>,
                CLSCTX_ALL,
            )
            .map_err(|e| anyhow!("创建音频设备枚举器失败: {}", classify(&e)))?;

            // 1) 默认渲染设备优先
            let mut reasons: Vec<String> = Vec::new();
            if let Ok(dev) = enumerator.GetDefaultAudioEndpoint(eRender, eConsole) {
                match init_device(&dev) {
                    Ok(opened) => return Ok(opened),
                    Err(e) => reasons.push(format!("默认设备: {e}")),
                }
            } else {
                reasons.push("默认渲染设备不存在".into());
            }

            // 2) 其余渲染设备（默认设备被独占时的兜底）
            let collection = enumerator
                .EnumAudioEndpoints(eRender, DEVICE_STATE(DEVICE_STATE_ACTIVE))
                .map_err(|e| anyhow!("枚举音频输出设备失败: {}", classify(&e)))?;
            let count = collection.GetCount().unwrap_or(0);
            for i in 0..count {
                let Ok(dev) = collection.Item(i) else {
                    continue;
                };
                match init_device(&dev) {
                    Ok(opened) => {
                        info!("🔈 默认设备不可用，改用第 {} 块输出设备", i + 1);
                        return Ok(opened);
                    }
                    Err(e) => reasons.push(format!("设备#{i}: {e}")),
                }
            }
            Err(anyhow!(
                "系统声音采集不可用（无音频输出设备或全部被占用）: {}",
                reasons.join("; ")
            ))
        }
    }

    fn init_device(dev: &IMMDevice) -> Result<Opened> {
        unsafe {
            let client: IAudioClient = dev
                .Activate(CLSCTX_ALL, None)
                .map_err(|e| anyhow!("激活音频客户端失败: {}", classify(&e)))?;
            let mix = client
                .GetMixFormat()
                .map_err(|e| anyhow!("读取设备混音格式失败: {}", classify(&e)))?;
            if mix.is_null() {
                return Err(anyhow!("设备混音格式为空"));
            }
            let (rate, channels, bits, tag) = read_format(mix);

            // 先按设备原生混音格式初始化（loopback 必须共享模式）
            let mut init = client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                STREAMFLAGS_LOOPBACK,
                BUFFER_DURATION_HNS,
                0,
                mix,
                None,
            );
            let kind = match (tag, bits) {
                (WAVE_FORMAT_PCM, 16) => Some(SampleKind::I16),
                (WAVE_FORMAT_PCM, 32) => Some(SampleKind::I32),
                (WAVE_FORMAT_IEEE_FLOAT, 32) => Some(SampleKind::F32),
                _ => None,
            };
            let mut used_rate = rate;
            let mut used_ch = channels;
            let mut used_kind = kind;

            if init.is_err() || kind.is_none() {
                let code = init.as_ref().err().map(|e| e.code().0 as u32).unwrap_or(0);
                // 采样率/位深不匹配：自建 16bit PCM 格式重试（设备会在内部转换）
                let ch = channels.clamp(1, 2);
                let wfx = WAVEFORMATEX {
                    wFormatTag: WAVE_FORMAT_PCM,
                    nChannels: ch,
                    nSamplesPerSec: rate.max(8_000),
                    nAvgBytesPerSec: rate.max(8_000) * 2 * ch as u32,
                    nBlockAlign: 2 * ch,
                    wBitsPerSample: 16,
                    cbSize: 0,
                };
                // 共享模式下设备只接受自己的混音格式；请求不同格式必须让音频引擎做
                // 格式转换（AUTOCONVERTPCM）与重采样（SRC_DEFAULT_QUALITY），
                // 否则 24bit/32bit 混音设备会直接返回 AUDCLNT_E_UNSUPPORTED_FORMAT。
                warn!(
                    "🔈 设备混音格式不可用（{}Hz {}ch {}bit tag={}，{}），改用 16bit PCM + 自动转换重试",
                    rate,
                    channels,
                    bits,
                    tag,
                    if code == 0 {
                        "位深不支持".to_string()
                    } else {
                        audio_error_text(code).to_string()
                    }
                );
                init = client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    STREAMFLAGS_LOOPBACK
                        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                    BUFFER_DURATION_HNS,
                    0,
                    &wfx,
                    None,
                );
                used_rate = rate.max(8_000);
                used_ch = ch;
                used_kind = Some(SampleKind::I16);
            }

            // 混音格式由系统分配，必须释放（自建的 wfx 在栈上，不需要）
            CoTaskMemFree(Some(mix as *const std::ffi::c_void));

            if let Err(e) = init {
                return Err(anyhow!("初始化 loopback 流失败: {}", classify(&e)));
            }
            let Some(kind) = used_kind else {
                return Err(anyhow!("不支持的设备采样位深: {bits}bit tag={tag}"));
            };
            let capture: IAudioCaptureClient = client
                .GetService()
                .map_err(|e| anyhow!("获取采集客户端失败: {}", classify(&e)))?;
            Ok(Opened {
                client,
                capture,
                format: CaptureFormat {
                    sample_rate: used_rate,
                    channels: used_ch,
                },
                kind,
                label: "系统输出（WASAPI loopback）".to_string(),
            })
        }
    }
}

// ============================================================
// 非 Windows：明确不支持（不做假实现）
// ============================================================
#[cfg(not(windows))]
mod imp {
    use anyhow::{Result, anyhow};

    use super::CaptureFormat;

    pub struct LoopbackCapture {
        format: CaptureFormat,
    }

    impl LoopbackCapture {
        pub fn label(&self) -> &str {
            "不可用"
        }
        pub fn format(&self) -> CaptureFormat {
            self.format
        }
    }

    pub fn start<F>(_sink: F) -> Result<LoopbackCapture>
    where
        F: FnMut(&[i16], CaptureFormat) + Send + 'static,
    {
        Err(anyhow!(
            "系统声音采集仅支持 Windows（WASAPI loopback）；当前平台保持禁用"
        ))
    }
}

pub use imp::{LoopbackCapture, start};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_format_is_copy_and_comparable() {
        let f = CaptureFormat {
            sample_rate: 48_000,
            channels: 2,
        };
        let g = f;
        assert_eq!(f, g);
        assert_eq!(f.sample_rate, 48_000);
    }

    #[cfg(not(windows))]
    #[test]
    fn unsupported_platform_reports_error_not_panic() {
        assert!(!supported());
        let r = start(|_, _| {});
        assert!(r.is_err(), "非 Windows 平台必须明确返回错误");
    }
}
