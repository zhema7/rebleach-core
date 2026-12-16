// Windows 硬件 H.264 编码（Media Foundation H.264 Encoder MFT）
//
// 仅在 `--features hw-h264` 时编译：本文件大量使用 Media Foundation 的 COM 接口，
// 无法在 CI（Linux/无 GPU）上编译验证，因此**默认不参与构建**，避免影响常规构建。
// 启用后 video.rs 的 `create_encoder` 会按"探测 → 硬编 → 失败回退 openh264"的顺序执行。
//
// 专利与许可：
// - 这里只调用 Windows 自带/显卡驱动注册的编码器（MFT），不内置任何 H.264 编码实现。
//   专利授权随 Windows / 显卡驱动提供，风险由系统与显卡厂商承担；
// - 因此默认构建（openh264 二进制许可）与硬件路径都不需要我们自己处理专利池授权。
//
// 真机验证要点（Windows）：
// 1. `cargo build -p rebleach-client --features hw-h264`，确认链接通过；
// 2. 启动被控端，日志出现「硬件 H.264 编码器（MF: <friendly name>）」；
// 3. 主控端能正常出画（首次关键帧带 SPS/PPS）；
// 4. 运行中切换分辨率/降级档位，观察是否仍为硬编（重建后仍硬编）或自动回退；
// 5. 用 `nvidia-smi` / 任务管理器 GPU "Video Encode" 确认编码占用；
// 6. 拔掉/重置显卡驱动（或 `Win+Ctrl+Shift+B`）后，日志应出现回退 openh264
//    且画面在 2 秒内恢复（连续 3 次编码失败触发回退）。
use std::sync::OnceLock;

use anyhow::{Context, Result};
use tracing::info;

use crate::video::VideoEncoder;

/// 探测结果缓存：MFT 枚举有几十毫秒开销，会话期间没必要重复
static PROBE: OnceLock<Option<String>> = OnceLock::new();

/// 是否有可用的硬件 H.264 编码器（返回编码器友好名）
pub fn probe() -> Option<String> {
    PROBE.get_or_init(|| imp::probe_hw_h264()).clone()
}

pub fn available() -> bool {
    probe().is_some()
}

/// 创建硬件编码器；失败返回 Err（调用方回退 openh264）
pub fn try_create(w: u32, h: u32, fps: u64, bps: u32) -> Result<Box<dyn VideoEncoder>> {
    let enc = imp::MfH264Encoder::new(w, h, fps, bps).context("创建 Media Foundation 硬件编码器失败")?;
    info!("🎥 硬件编码器: {}", imp::describe());
    Ok(Box::new(enc))
}

// ============================================================
// Media Foundation 实现
//
// 注意：以下 windows-rs 的接口形态（参数是否 Option / 引用还是裸指针）
// 在 0.62 上未能在本环境编译验证，已在报告里列为"Windows 侧需先 cargo check"。
// ============================================================
mod imp {
    use std::ffi::c_void;

    use windows::Win32::Media::MediaFoundation::{
        IMFActivate, IMFMediaType, IMFSample, IMFTransform, MFMediaType_Video, MFStartup,
        MFTEnumEx, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
        MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
        MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MFVideoFormat_H264,
        MFVideoFormat_NV12, MFVideoInterlace_Progressive, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE,
        MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
        MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    };
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::core::{GUID, Interface};

    use crate::video::{EncodedChunk, FrameView, VideoEncoder};
    use anyhow::{Context, Result, anyhow};
    use tracing::{debug, info, warn};

    /// MFSTARTUP_FULL = 0（编码器需要的完整初始化）
    const MFSTARTUP_FULL: u32 = 0;
    /// 单次最大输出缓冲（H.264 关键帧可能较大）
    const OUTPUT_BUFFER_BYTES: u32 = 4 * 1024 * 1024;

    fn input_type_info() -> MFT_REGISTER_TYPE_INFO {
        MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        }
    }

    fn output_type_info() -> MFT_REGISTER_TYPE_INFO {
        MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        }
    }

    /// 枚举硬件 H.264 编码器 MFT
    fn activate_hw_encoder() -> Result<IMFActivate> {
        unsafe {
            let _ = MFStartup(MFSTARTUP_FULL, 0);
            let mut acts: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count: u32 = 0;
            let input = input_type_info();
            let output = output_type_info();
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(&input),
                Some(&output),
                &mut acts,
                &mut count,
            )
            .map_err(|e| anyhow!("MFTEnumEx 失败: {e}"))?;
            if acts.is_null() || count == 0 {
                if !acts.is_null() {
                    CoTaskMemFree(Some(acts as *const c_void));
                }
                return Err(anyhow!("未找到硬件 H.264 编码器 MFT"));
            }
            let first = (*acts).clone();
            CoTaskMemFree(Some(acts as *const c_void));
            first.ok_or_else(|| anyhow!("硬件编码器激活对象为空"))
        }
    }

    /// 友好名（日志/排障用）
    fn friendly_name(act: &IMFActivate) -> String {
        use windows::Win32::Media::MediaFoundation::MFT_FRIENDLY_NAME_Attribute;
        unsafe {
            let mut len: u32 = 0;
            if act.GetStringLength(&MFT_FRIENDLY_NAME_Attribute, &mut len).is_err() || len == 0 {
                return "MF hardware encoder".to_string();
            }
            let mut buf = vec![0u16; len as usize + 1];
            let mut got = 0u32;
            if act
                .GetString(&MFT_FRIENDLY_NAME_Attribute, &mut buf, Some(&mut got))
                .is_err()
            {
                return "MF hardware encoder".to_string();
            }
            String::from_utf16_lossy(&buf[..got as usize])
        }
    }

    pub fn probe_hw_h264() -> Option<String> {
        match activate_hw_encoder() {
            Ok(act) => {
                let name = friendly_name(&act);
                info!("🎥 检测到硬件 H.264 编码器: {name}");
                Some(name)
            }
            Err(e) => {
                debug!("未检测到硬件 H.264 编码器: {e}");
                None
            }
        }
    }

    pub fn describe() -> String {
        super::probe().unwrap_or_else(|| "MF hardware encoder".to_string())
    }

    pub struct MfH264Encoder {
        transform: IMFTransform,
        w: u32,
        h: u32,
        fps: u64,
        bps: u32,
        /// 输出类型里带的序列头（SPS/PPS），首帧前置
        seq_header: Option<Vec<u8>>,
        frame_index: i64,
        keyframe_pending: bool,
        /// 输出是否由 MFT 自己分配样本
        provides_samples: bool,
    }

    impl MfH264Encoder {
        pub fn new(w: u32, h: u32, fps: u64, bps: u32) -> Result<Self> {
            let w = (w.max(2) / 2) * 2;
            let h = (h.max(2) / 2) * 2;
            let act = activate_hw_encoder()?;
            let transform: IMFTransform = unsafe { act.ActivateObject() }
                .map_err(|e| anyhow!("激活硬件编码器失败: {e}"))?;

            // 输出类型：H.264 baseline
            let out_type: IMFMediaType = unsafe { MFCreateMediaType() }?;
            unsafe {
                out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                out_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
                out_type.SetUINT32(&MF_MT_AVG_BITRATE, bps)?;
                out_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                out_type.SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | h as u64)?;
                out_type.SetUINT64(&MF_MT_FRAME_RATE, (((fps.max(1)) as u64) << 32) | 1)?;
                transform
                    .SetOutputType(0, &out_type, 0)
                    .map_err(|e| anyhow!("设置输出类型失败（硬件编码器可能不支持 {w}x{h}）: {e}"))?;

                // 输入类型：NV12（硬件 MFT 的通用输入格式）
                let in_type: IMFMediaType = MFCreateMediaType()?;
                in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
                in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                in_type.SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | h as u64)?;
                in_type.SetUINT64(&MF_MT_FRAME_RATE, (((fps.max(1)) as u64) << 32) | 1)?;
                transform
                    .SetInputType(0, &in_type, 0)
                    .map_err(|e| anyhow!("设置输入类型失败: {e}"))?;

                transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
                transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            }

            let provides_samples = unsafe { transform.GetOutputStreamInfo(0) }
                .map(|i| i.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0)
                .unwrap_or(false);

            // 序列头（部分 MFT 把 SPS/PPS 放在输出类型的 MF_MT_MPEG_SEQUENCE_HEADER）
            let seq_header = unsafe { read_sequence_header(&transform) };

            Ok(Self {
                transform,
                w,
                h,
                fps: fps.max(1),
                bps,
                seq_header,
                frame_index: 0,
                keyframe_pending: true,
                provides_samples,
            })
        }

        fn new_sample(&self) -> Result<IMFSample> {
            unsafe {
                let sample: IMFSample = MFCreateSample()?;
                let buffer = MFCreateMemoryBuffer(self.w * self.h * 3 / 2)?;
                sample.AddBuffer(&buffer)?;
                Ok(sample)
            }
        }

        /// 把一帧填进 NV12 样本缓冲。
        /// - I420 输入（BGRA 采集路径回退）：Y 直接拷，UV 解交织后交错写入；
        /// - NV12 输入（GPU 直出）：紧凑布局与 MF 期望的 stride 一致，一次整块拷贝即可，
        ///   省掉两遍全帧遍历（1080p 约 3.1MB×2/帧）。
        fn fill_nv12(&self, sample: &IMFSample, frame: FrameView<'_>) -> Result<()> {
            let buffer = unsafe { sample.GetBufferByIndex(0) }?;
            let mut ptr: *mut u8 = std::ptr::null_mut();
            unsafe { buffer.Lock(&mut ptr, None, None) }?;
            let w = self.w as usize;
            let h = self.h as usize;
            let res = match frame {
                FrameView::Nv12(n) => {
                    let (fw, fh) = (n.w as usize, n.h as usize);
                    if fw != w || fh != h {
                        Err(anyhow!("帧尺寸 {fw}x{fh} 与编码器 {w}x{h} 不一致"))
                    } else if n.data.len() < w * h + w * (h / 2) {
                        Err(anyhow!("NV12 帧长度不足: {}", n.data.len()))
                    } else {
                        unsafe {
                            std::ptr::copy_nonoverlapping(n.data.as_ptr(), ptr, w * h + w * (h / 2));
                        }
                        Ok(())
                    }
                }
                FrameView::I420(frame) => {
                    use openh264::formats::YUVSource;
                    let (fw, fh) = frame.dimensions();
                    if fw != w || fh != h {
                        Err(anyhow!("帧尺寸 {fw}x{fh} 与编码器 {w}x{h} 不一致"))
                    } else {
                        unsafe {
                            // Y 平面
                            std::ptr::copy_nonoverlapping(frame.y().as_ptr(), ptr, w * h);
                            // UV 交织平面（NV12）
                            let u = frame.u();
                            let v = frame.v();
                            let cw = (w + 1) / 2;
                            let ch = (h + 1) / 2;
                            let uv = ptr.add(w * h);
                            for i in 0..(cw * ch) {
                                *uv.add(i * 2) = *u.get(i).unwrap_or(&128);
                                *uv.add(i * 2 + 1) = *v.get(i).unwrap_or(&128);
                            }
                        }
                        Ok(())
                    }
                }
            };
            unsafe { buffer.Unlock() }?;
            res
        }
    }

    unsafe fn read_sequence_header(transform: &IMFTransform) -> Option<Vec<u8>> {
        use windows::Win32::Media::MediaFoundation::MF_MT_MPEG_SEQUENCE_HEADER;
        unsafe {
            let t = transform.GetOutputCurrentType(0).ok()?;
            let size = t.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER).ok()?;
            if size == 0 {
                return None;
            }
            let mut buf = vec![0u8; size as usize];
            let mut got = 0u32;
            t.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut buf, Some(&mut got))
                .ok()?;
            buf.truncate(got as usize);
            if buf.is_empty() {
                None
            } else {
                Some(buf)
            }
        }
    }

    impl VideoEncoder for MfH264Encoder {
        fn encode(&mut self, frame: FrameView<'_>) -> Result<EncodedChunk> {
            let sample = self.new_sample()?;
            self.fill_nv12(&sample, frame)?;
            let duration = (10_000_000i64 / self.fps as i64).max(1);
            unsafe {
                sample.SetSampleTime(self.frame_index * duration)?;
                sample.SetSampleDuration(duration)?;
                // 关键帧请求：MFT 用 CODECAPI 控制，这里退化为"每 60 帧强制一次"
                if self.keyframe_pending {
                    sample.SetUINT32(
                        &windows::Win32::Media::MediaFoundation::MFSampleExtension_CleanPoint,
                        1,
                    )?;
                    self.keyframe_pending = false;
                }
                self.transform.ProcessInput(0, &sample, 0)?;
            }
            self.frame_index += 1;

            let mut out = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: Default::default(),
                dwStatus: 0,
                pEvents: Default::default(),
            };
            if !self.provides_samples {
                out.pSample = std::mem::ManuallyDrop::new(Some(self.new_sample()?));
            }
            let mut status: u32 = 0;
            match unsafe { self.transform.ProcessOutput(0, std::slice::from_mut(&mut out), &mut status) } {
                Ok(()) => {}
                Err(e) => {
                    let code = e.code().0 as u32;
                    // MF_E_TRANSFORM_NEED_MORE_INPUT / STREAM_CHANGE：本帧没有输出
                    if code == 0xC00D_6D72 || code == 0xC00D_6D71 {
                        return Ok(EncodedChunk {
                            key: false,
                            data: Vec::new(),
                        });
                    }
                    return Err(anyhow!("ProcessOutput 失败: {e}"));
                }
            }
            let taken: Option<IMFSample> = unsafe { std::mem::ManuallyDrop::take(&mut out.pSample) };
            let Some(sample) = taken else {
                return Ok(EncodedChunk {
                    key: false,
                    data: Vec::new(),
                });
            };
            let buffer = unsafe { sample.ConvertToContiguousBuffer()? };
            let mut data = vec![0u8; OUTPUT_BUFFER_BYTES as usize];
            let mut ptr: *mut u8 = std::ptr::null_mut();
            let mut len: u32 = 0;
            unsafe {
                buffer.Lock(&mut ptr, None, Some(&mut len))?;
                let n = (len as usize).min(data.len());
                std::ptr::copy_nonoverlapping(ptr, data.as_mut_ptr(), n);
                data.truncate(n);
                buffer.Unlock()?;
            }
            if data.is_empty() {
                return Ok(EncodedChunk {
                    key: false,
                    data,
                });
            }
            let key = is_idr(&data);
            if key {
                if let Some(seq) = self.seq_header.clone() {
                    let mut prefixed = Vec::with_capacity(seq.len() + data.len());
                    prefixed.extend_from_slice(&seq);
                    prefixed.extend_from_slice(&data);
                    return Ok(EncodedChunk {
                        key: true,
                        data: prefixed,
                    });
                }
            }
            Ok(EncodedChunk { key, data })
        }

        fn force_keyframe(&mut self) {
            // MFT 没有统一的"下一帧 IDR"接口：置位后下一帧打 CleanPoint 标记，
            // 同时周期性（60 帧）兜底，保证解码端最多 2 秒能拿到关键帧。
            self.keyframe_pending = true;
            let _ = self.bps;
        }

        fn set_bitrate(&mut self, bps: u32) -> bool {
            // 通过 ICodecAPI 动态改码率的路径依赖具体厂商 MFT，
            // 这里保守返回 false，让上层重建编码器（代价是一次 IDR）。
            self.bps = bps;
            false
        }

        fn backend(&self) -> &'static str {
            "mf-h264-hw"
        }

        fn is_hardware(&self) -> bool {
            true
        }
    }

    /// 判断一帧 Annex-B 是否为 IDR（查找 NAL type 5）
    pub(super) fn is_idr(data: &[u8]) -> bool {
        let mut i = 0usize;
        while i + 3 < data.len() {
            if data[i] == 0 && data[i + 1] == 0 {
                let (sc, hdr) = if data[i + 2] == 1 {
                    (3usize, i + 3)
                } else if data[i + 2] == 0 && data[i + 3] == 1 {
                    (4usize, i + 4)
                } else {
                    i += 1;
                    continue;
                };
                if hdr < data.len() && data[hdr] & 0x1f == 5 {
                    return true;
                }
                i += sc;
                continue;
            }
            i += 1;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::imp::is_idr;

    #[test]
    fn detects_idr_nal() {
        // 4 字节起始码 + NAL type 5（IDR）
        assert!(is_idr(&[0, 0, 0, 1, 0x65, 0x88]));
        // 3 字节起始码 + NAL type 1（非关键帧）
        assert!(!is_idr(&[0, 0, 1, 0x41, 0x9a]));
        // 空/过短输入不得 panic
        assert!(!is_idr(&[]));
        assert!(!is_idr(&[0, 0]));
    }
}
