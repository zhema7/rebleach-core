// Rebleach 客户端核心库
// protocol / identity / tls / session 与平台无关；
// audio / capture / control / video / viewer / desktop 属于桌面端专属（需要 cpal / openh264 / enigo / winit / windows）。
// Android 端走 `android` feature，仅编译纯 Rust 核心，平台能力（MediaProjection / MediaCodec / 无障碍）由 Kotlin 提供。

#[cfg(feature = "desktop")]
pub mod audio;
/// 音频编解码与线上帧格式（平台中立：Linux 上可 `cargo test --no-default-features`）
pub mod audio_codec;
/// 系统声音采集（Windows WASAPI loopback；其它平台明确不支持）
#[cfg(feature = "desktop")]
pub mod audio_loopback;
#[cfg(feature = "desktop")]
pub mod capture;
#[cfg(feature = "desktop")]
pub mod control;
#[cfg(all(feature = "desktop", target_os = "windows"))]
pub mod desktop;
#[cfg(all(feature = "desktop", target_os = "windows"))]
pub mod window_placement;
pub mod frame_assembler;
/// DataChannel 单写者队列（term / tunnel 有序发送，仅 Windows 被控端使用）
#[cfg(all(feature = "desktop", target_os = "windows"))]
mod dc_writer;
pub mod identity;
pub mod media;
pub mod protocol;

pub mod rbf1;

#[cfg(feature = "desktop")]
pub mod webviewer;
/// 录制端落盘：H.264 直封 MP4（不转码）+ Ogg Opus / WAV + 分段 + 审计（平台中立）
pub mod recorder;
pub mod session;
pub mod term;
/// UIA 元素级寻址（被控端执行；非 Windows 构建返回明确的不支持错误）
pub mod uia;
pub mod tunnel;
pub mod headless;
pub mod asciicast;
pub mod sshd;
#[cfg(all(feature = "desktop", windows))]
pub mod sshd_impl;
pub mod cli;
pub mod tls;
#[cfg(target_os = "android")]
pub mod jni;
#[cfg(feature = "desktop")]
pub mod video;
/// Windows 硬件 H.264 编码（Media Foundation MFT；默认不编译，需 feature hw-h264）
#[cfg(all(feature = "desktop", windows, feature = "hw-h264"))]
pub mod hwenc;
#[cfg(feature = "desktop")]
pub mod viewer;
