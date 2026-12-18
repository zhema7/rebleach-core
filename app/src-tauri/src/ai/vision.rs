// H.264 旁路解码与最新帧缓存。
// 只有 AI/MCP 请求截图时才创建解码器；普通人工观看不增加这部分 CPU。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use openh264::formats::YUVSource;
use parking_lot::Mutex;
use tokio::sync::Notify;

use super::tools::{FrameInfo, ObservedFrame};

struct Decoded {
    rgba: Vec<u8>,
    width: u32,
    height: u32,
    at: Instant,
}

struct Inner {
    decoded: Option<Arc<Decoded>>,
}

#[derive(Clone)]
pub struct FrameCache {
    inner: Arc<Mutex<Inner>>,
    decoder: Arc<Mutex<Option<openh264::decoder::Decoder>>>,
    failures: Arc<AtomicU32>,
    active: Arc<AtomicBool>,
    notify: Arc<Notify>,
    decoding: Arc<AtomicBool>,
    last_screenshot: Arc<Mutex<Option<ScreenshotCoord>>>,
    last_action: Arc<Mutex<Option<Instant>>>,
    last_used: Arc<Mutex<Instant>>,
}

#[derive(Debug, Clone, Copy)]
pub struct ScreenshotCoord {
    pub original_width: u32,
    pub original_height: u32,
    pub width: u32,
    pub height: u32,
}

impl Default for FrameCache {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameCache {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner { decoded: None })),
            decoder: Arc::new(Mutex::new(None)),
            failures: Arc::new(AtomicU32::new(0)),
            active: Arc::new(AtomicBool::new(false)),
            notify: Arc::new(Notify::new()),
            decoding: Arc::new(AtomicBool::new(false)),
            last_screenshot: Arc::new(Mutex::new(None)),
            last_action: Arc::new(Mutex::new(None)),
            last_used: Arc::new(Mutex::new(Instant::now())),
        }
    }

    /// 在 SessionEvent::Video 的同步回调中调用。只做拷贝，解码放到异步任务，
    /// 避免阻塞 WebRTC 事件分发。
    pub fn on_video(&self, key: bool, data: &[u8]) {
        if !self.active.load(Ordering::Relaxed) {
            return;
        }
        if self.last_used.lock().elapsed() > Duration::from_secs(30) {
            self.deactivate();
            return;
        }
        // 缓存已有最新帧时无需逐帧解码：AI 截图只需要较新的静帧。
        // 限制为约 4fps，显著降低长任务期间的 CPU。
        let fresh = self
            .inner
            .lock()
            .decoded
            .as_ref()
            .is_some_and(|f| f.at.elapsed() < Duration::from_millis(220));
        if fresh || self.decoding.swap(true, Ordering::AcqRel) {
            return;
        }
        // 只拷贝压缩帧，不持有任何缓存锁进入解码。
        let bytes = data.to_vec();
        let this = self.clone();
        tauri::async_runtime::spawn(async move {
            this.decode(bytes);
            this.decoding.store(false, Ordering::Release);
        });
    }

    pub fn activate(&self) {
        self.active.store(true, Ordering::Relaxed);
        *self.last_used.lock() = Instant::now();
    }

    pub fn deactivate(&self) {
        self.active.store(false, Ordering::Relaxed);
        *self.decoder.lock() = None;
    }

    fn decode(&self, data: Vec<u8>) {
        let mut decoder_guard = self.decoder.lock();
        if decoder_guard.is_none() {
            match openh264::decoder::Decoder::new() {
                Ok(d) => *decoder_guard = Some(d),
                Err(_) => {
                    self.failures.fetch_add(1, Ordering::Relaxed);
                    return;
                }
            }
        }
        let Some(decoder) = decoder_guard.as_mut() else {
            return;
        };
        match decoder.decode(&data) {
            Ok(Some(yuv)) => {
                let (w, h) = yuv.dimensions();
                let mut rgba = vec![0u8; w * h * 4];
                yuv.write_rgba8(&mut rgba);
                let frame = Arc::new(Decoded {
                    rgba,
                    width: w as u32,
                    height: h as u32,
                    at: Instant::now(),
                });
                // 仅在替换 Arc 时短暂持锁，不在锁内解码或分配图像。
                self.inner.lock().decoded = Some(frame);
                self.failures.store(0, Ordering::Relaxed);
                drop(decoder_guard);
                self.notify.notify_waiters();
            }
            Ok(None) => {}
            Err(_) => {
                let failures = self.failures.fetch_add(1, Ordering::Relaxed) + 1;
                if failures > 30 {
                    *decoder_guard = None;
                    self.failures.store(0, Ordering::Relaxed);
                }
            }
        }
    }

    pub fn info(&self) -> Option<FrameInfo> {
        self.inner.lock().decoded.as_ref().map(|f| FrameInfo {
            width: f.width,
            height: f.height,
            captured_at: f.at,
        })
    }

    pub fn reset(&self) {
        self.inner.lock().decoded = None;
        *self.decoder.lock() = None;
        self.failures.store(0, Ordering::Relaxed);
        self.active.store(false, Ordering::Relaxed);
        *self.last_screenshot.lock() = None;
        *self.last_action.lock() = None;
    }

    pub fn invalidate_coords(&self) {
        *self.last_screenshot.lock() = None;
        *self.last_action.lock() = None;
        self.inner.lock().decoded = None;
        *self.decoder.lock() = None;
        self.failures.store(0, Ordering::Relaxed);
    }

    pub fn mark_action(&self) {
        *self.last_action.lock() = Some(Instant::now());
    }

    pub fn map_point(&self, x: u32, y: u32) -> Result<(u32, u32), String> {
        let shot = self.last_screenshot.lock().ok_or_else(|| {
            "坐标已失效：请先调用 rb_screenshot；切换显示器后尤其需要重新截图".to_string()
        })?;
        if x >= shot.width || y >= shot.height {
            return Err(format!(
                "坐标 ({x},{y}) 超出最近截图范围 {}×{}；请重新截图并使用图片内坐标",
                shot.width, shot.height
            ));
        }
        let rx = ((x as u64 * shot.original_width as u64) / shot.width as u64).min(shot.original_width.saturating_sub(1) as u64) as u32;
        let ry = ((y as u64 * shot.original_height as u64) / shot.height as u64).min(shot.original_height.saturating_sub(1) as u64) as u32;
        Ok((rx, ry))
    }

    /// 最近一次截图（或 rb_observe）的图片尺寸；归一化坐标换算要用。
    pub fn screenshot_size(&self) -> Option<(u32, u32)> {
        self.last_screenshot.lock().map(|s| (s.width, s.height))
    }

    /// 快速观察：优先返回 1.5s 内的缓存帧；过期时请求关键帧并最多等 `wait`。
    /// 与 `snapshot` 的区别是不做 8s 长等待，便于模型在每步之间低成本确认画面。
    pub async fn quick(
        &self,
        max_width: u32,
        wait: Duration,
        request_keyframe: impl AsyncFn() -> Result<(), String>,
    ) -> Result<ObservedFrame, String> {
        const FRESH: Duration = Duration::from_millis(1500);
        self.activate();
        *self.last_used.lock() = Instant::now();
        if let Some(f) = self.cached_fresh(max_width, FRESH) {
            return Ok(f);
        }
        request_keyframe().await?;
        let deadline = Instant::now() + wait;
        loop {
            if let Some(f) = self.cached_fresh(max_width, FRESH) {
                return Ok(f);
            }
            let remain = deadline.saturating_duration_since(Instant::now());
            if remain.is_zero() {
                // 等不到新帧就退回任意缓存帧，由调用方按 age_ms 标注是否过期。
                return self
                    .fresh_jpeg(max_width, false)
                    .ok_or_else(|| "暂无可用画面：请先调用 rb_screenshot 建立画面".to_string());
            }
            let _ = tokio::time::timeout(remain.min(Duration::from_millis(300)), self.notify.notified())
                .await;
        }
    }

    /// 缓存帧且年龄不超过 `max_age`；after_action 依据最近一次动作时间判定。
    fn cached_fresh(&self, max_width: u32, max_age: Duration) -> Option<ObservedFrame> {
        let f = self.inner.lock().decoded.clone()?;
        if f.at.elapsed() > max_age {
            return None;
        }
        let after_action = self
            .last_action
            .lock()
            .is_none_or(|t| f.at >= t);
        drop(f);
        self.fresh_jpeg(max_width, after_action)
    }

    pub async fn snapshot(
        &self,
        max_width: u32,
        request_keyframe: impl AsyncFn() -> Result<(), String>,
    ) -> Result<ObservedFrame, String> {
        self.activate();
        *self.last_used.lock() = Instant::now();
        let started = Instant::now();
        let action_at = *self.last_action.lock();
        // 无动作时可返回当前较新的静帧；有动作时必须等到动作后解码出的帧。
        let baseline = action_at.or_else(|| self.info().map(|f| f.captured_at));
        if self.info().is_none() || action_at.is_some() {
            request_keyframe().await?;
        }
        let deadline = started + Duration::from_secs(8);
        // 普通点击后给画面约 2.5s 更新；静止桌面可能没有新帧，不能无限等待。
        let settle_deadline = if action_at.is_some() {
            Some(started + Duration::from_millis(2500))
        } else {
            None
        };
        loop {
            let after_action = action_at.is_none_or(|t| {
                self.info().is_some_and(|f| f.captured_at >= t)
            });
            if let Some(frame) = self.fresh_jpeg(max_width, after_action) {
                let is_new = baseline.is_none_or(|t| frame.info.captured_at >= t);
                let fresh_enough = frame.info.captured_at.elapsed() < Duration::from_secs(30);
                if fresh_enough && (is_new || settle_deadline.is_some_and(|d| Instant::now() >= d)) {
                    return Ok(frame);
                }
            }
            if Instant::now() >= deadline {
                if let Some(frame) = self.fresh_jpeg(max_width, false) {
                    if frame.info.captured_at.elapsed() < Duration::from_secs(30) {
                        return Ok(frame);
                    }
                }
                return Err("等待远程画面超时：请确认被控端屏幕共享已开启，且未处于安全桌面/UAC 界面".into());
            }
            request_keyframe().await?;
            let remain = deadline.saturating_duration_since(Instant::now());
            let _ = tokio::time::timeout(remain.min(Duration::from_secs(2)), self.notify.notified()).await;
        }
    }

    fn fresh_jpeg(&self, max_width: u32, after_action: bool) -> Option<ObservedFrame> {
        // 克隆 Arc 后立即释放缓存锁；RGBA 缓冲只共享、不复制。
        let f = self.inner.lock().decoded.clone()?;
        let original_width = f.width;
        let original_height = f.height;
        let scale = if original_width > max_width {
            max_width as f32 / original_width as f32
        } else {
            1.0
        };
        let out_w = ((original_width as f32 * scale).round() as u32).max(1);
        let out_h = ((original_height as f32 * scale).round() as u32).max(1);

        let img = image::RgbaImage::from_raw(original_width, original_height, f.rgba.clone())?;
        let rgb = image::DynamicImage::ImageRgba8(img).to_rgb8();
        let resized = if out_w == original_width {
            rgb
        } else {
            image::imageops::resize(&rgb, out_w, out_h, image::imageops::FilterType::Triangle)
        };
        let mut jpeg = Vec::new();
        let mut cursor = std::io::Cursor::new(&mut jpeg);
        let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut cursor, 78);
        encoder.encode_image(&resized).ok()?;

        Some(ObservedFrame {
            jpeg,
            info: FrameInfo {
                width: original_width,
                height: original_height,
                captured_at: f.at,
            },
            original_width,
            original_height,
            screenshot_width: out_w,
            screenshot_height: out_h,
            after_action,
        })
    }
}

impl ObservedFrame {
    pub fn remember_coordinates(&self, cache: &FrameCache) {
        *cache.last_screenshot.lock() = Some(ScreenshotCoord {
            original_width: self.original_width,
            original_height: self.original_height,
            width: self.screenshot_width,
            height: self.screenshot_height,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_resized_screenshot_to_encoded_frame() {
        let cache = FrameCache::new();
        *cache.last_screenshot.lock() = Some(ScreenshotCoord {
            original_width: 1920,
            original_height: 1080,
            width: 1280,
            height: 720,
        });
        assert_eq!(cache.map_point(640, 360).unwrap(), (960, 540));
        assert_eq!(cache.map_point(0, 0).unwrap(), (0, 0));
        assert!(cache.map_point(1280, 10).is_err());
        assert!(cache.map_point(10, 720).is_err());
        cache.invalidate_coords();
        assert!(cache.map_point(10, 10).is_err());
    }

    #[test]
    fn missing_screenshot_requires_observation() {
        let cache = FrameCache::new();
        assert!(cache.map_point(1, 1).is_err());
    }
}
