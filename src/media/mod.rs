//! Media ownership and module boundaries.

pub(crate) mod audio;
pub(crate) mod av1;
pub(crate) mod codec_parameters;
#[cfg(not(target_os = "android"))]
pub(crate) mod decoder;
#[cfg(target_os = "android")]
pub(crate) mod decoder {
    use anyhow::Result;
    pub(crate) fn detect_native_decoder_support(
        _profile: super::ConnectionMediaProfile,
        _stop: tokio_util::sync::CancellationToken,
    ) -> Result<crate::protocol::capability::DeviceCapability> {
        Ok(crate::protocol::capability::DeviceCapability::default())
    }
}
#[cfg(not(target_os = "android"))]
pub(crate) mod decoder_pool;
pub(crate) mod decoder_result;
#[cfg(not(target_os = "android"))]
pub(crate) mod microphone;
#[cfg(target_os = "android")]
pub(crate) mod microphone {
    use anyhow::Result;
    use std::sync::Weak;
    use std::sync::Arc;
    use webrtc::peer_connection::RTCPeerConnection;
    use webrtc::rtp_transceiver::rtp_sender::RTCRtpSender;
    use webrtc::track::track_local::track_local_static_rtp::TrackLocalStaticRTP;

    pub(crate) use crate::media::audio::encoder::Config as Encoding;

    #[derive(Clone, Default)]
    pub(crate) struct Snapshot {
        pub enabled: bool,
        pub pending: bool,
        pub remote_active: bool,
        pub capturing: bool,
        pub device: String,
        pub error: Option<String>,
        pub level: f32,
    }

    #[derive(Clone)]
    pub(crate) struct Microphone {
        quality_updates: tokio::sync::watch::Sender<Option<crate::media::audio::encoder::Quality>>,
    }
    impl Default for Microphone {
        fn default() -> Self {
            Self::new()
        }
    }
    impl Microphone {
        pub(crate) fn new() -> Self {
            Self {
                quality_updates: tokio::sync::watch::channel(None).0,
            }
        }
        pub(crate) fn quality_updates(
            &self,
        ) -> tokio::sync::watch::Receiver<Option<crate::media::audio::encoder::Quality>> {
            self.quality_updates.subscribe()
        }
        pub(crate) fn snapshot(&self) -> Snapshot {
            Snapshot::default()
        }
        pub(crate) fn configured(&self) -> bool {
            false
        }
        pub(crate) fn configure(&self, _encoding: Option<Encoding>) {}
        pub(crate) fn start(&self) -> Result<()> {
            Ok(())
        }
        pub(crate) fn request(&self, _seq: i64, _enabled: bool) {}
        pub(crate) fn response(&self, _seq: i64, _code: i32) {}
        pub(crate) fn send_failed(&self, _seq: i64, _error: &str) -> bool {
            false
        }
        pub(crate) fn event(&self, _action: i32) {}
        pub(crate) fn disconnect(&self) {}
        pub(crate) fn needs_cleanup(&self) -> bool {
            false
        }
        pub(crate) fn stop(&self) {}
        pub(crate) async fn close(&self) {}
        pub(crate) async fn feedback(&self, _sender: Arc<RTCRtpSender>) {}
        pub(crate) async fn send_reports(
            &self,
            _connection: Weak<RTCPeerConnection>,
            _sender: Arc<RTCRtpSender>,
        ) {
        }
        pub(crate) async fn send(&self, _track: Arc<TrackLocalStaticRTP>) {}
    }
}
pub(crate) mod video_color;
pub(crate) mod video_format;

mod profile;
pub use profile::*;
pub mod preferences;
pub mod selection;

pub(crate) mod capture;
pub(crate) mod encoding;
pub(crate) mod geometry;
pub use crate::platform::display::detect_local_display;
pub(crate) use crate::platform::display::local_display_dimensions;

#[cfg(not(target_os = "android"))]
pub(crate) mod decode_api;
#[cfg(target_os = "android")]
pub(crate) mod decode_api {
    #[derive(Debug, thiserror::Error)]
    #[error("decode unavailable on android host")]
    pub(crate) enum DecodeError {
        Unsupported,
        HardwareFailure,
        NeedKeyframe,
        Closed,
        NoBackend,
        InvalidInput,
    }
}
