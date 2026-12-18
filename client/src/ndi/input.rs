use std::sync::Arc;
use std::time::Duration;

use grafton_ndi::{
    Finder, FinderOptions, FrameSync, Ndi, PixelFormat, Receiver, ReceiverBandwidth,
    ReceiverColorFormat, ReceiverOptions, ScanType,
};
use tracing::{info, warn};

use crate::media::video_conv::{rgba_to_i420_letterbox, uyvy_to_i420_letterbox, I420Frame};

/// Pulls 30 fps frames from a subnet NDI source using `Receiver` + `FrameSync`
/// and converts/letterboxes them into 1280×720 planar I420.
pub struct NdiInputSession {
    framesync: FrameSync,
    pub source_name: String,
}

impl NdiInputSession {
    /// Discovers `target_name` on the LAN and attaches a `FrameSync` receiver.
    pub fn connect(ndi: &Arc<Ndi>, target_name: &str, timeout: Duration) -> Option<Self> {
        let trimmed = target_name.trim();
        if trimmed.is_empty() {
            return None;
        }

        let finder = Finder::new(ndi, &FinderOptions::new().show_local_sources(true)).ok()?;
        let source = match finder.find_source_by_name(trimmed, timeout) {
            Ok(Some(s)) => s,
            Ok(None) => {
                // Fallback: substring match across discovered sources
                let list = finder.find_sources(Duration::from_millis(200)).ok()?;
                list.into_iter().find(|s| s.name().contains(trimmed))?
            }
            Err(err) => {
                warn!("NDI lookup error for '{trimmed}': {err}");
                return None;
            }
        };

        let resolved_name = source.name().to_string();
        let rx_opts = ReceiverOptions::new(source)
            .color_format(ReceiverColorFormat::UyvyBgra)
            .bandwidth(ReceiverBandwidth::Highest)
            .name("conf-client-rx");

        let receiver = match Receiver::new(ndi, &rx_opts) {
            Ok(r) => r,
            Err(err) => {
                warn!("Failed to create NDI Receiver for '{resolved_name}': {err}");
                return None;
            }
        };

        let framesync = match FrameSync::new(receiver) {
            Ok(fs) => fs,
            Err(rejected) => {
                warn!(
                    "Failed to attach NDI FrameSync for '{resolved_name}': {}",
                    rejected.error()
                );
                return None;
            }
        };

        info!("Connected NDI input '{resolved_name}' via FrameSync");
        Some(Self {
            framesync,
            source_name: resolved_name,
        })
    }

    /// Captures the latest synchronized frame into `dst` (1280×720 I420).
    /// Returns `true` if a video frame was delivered.
    pub fn capture_video_into(&self, dst: &mut I420Frame) -> bool {
        let frame_ref = match self.framesync.capture_video_ref(ScanType::Progressive) {
            Ok(Some(f)) => f,
            Ok(None) => return false,
            Err(err) => {
                warn!("NDI FrameSync capture error on '{}': {err}", self.source_name);
                return false;
            }
        };

        let w = frame_ref.width() as usize;
        let h = frame_ref.height() as usize;
        let stride = frame_ref.line_stride_bytes();
        let Some(data) = frame_ref.data() else {
            return false;
        };

        match frame_ref.pixel_format() {
            PixelFormat::Uyvy | PixelFormat::Uyva => {
                uyvy_to_i420_letterbox(data, stride, w, h, dst);
                true
            }
            PixelFormat::Bgra | PixelFormat::Bgrx => {
                rgba_to_i420_letterbox(data, stride, w, h, true, dst);
                true
            }
            PixelFormat::Rgba | PixelFormat::Rgbx => {
                rgba_to_i420_letterbox(data, stride, w, h, false, dst);
                true
            }
            other => {
                warn!("Unsupported NDI input pixel format: {other:?}");
                false
            }
        }
    }
}
