//! Features ownership and module boundaries.

pub(crate) mod clipboard;
#[cfg(not(target_os = "android"))]
pub(crate) mod drag_drop;
#[cfg(target_os = "android")]
pub(crate) mod drag_drop {
    use crate::media::capture::Screen;
    use anyhow::Result;
    use std::sync::Arc;
    use tokio::sync::mpsc;

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Role {
        Controller,
        Host,
    }
    #[derive(Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
    pub(crate) struct HostPolicy {
        pub token: u64,
        pub enabled: bool,
        pub screens: Vec<Screen>,
    }
    pub(crate) struct Outgoing {
        pub token: u64,
        pub bulk: bool,
        pub data: Vec<u8>,
    }
    #[derive(Clone)]
    pub(crate) struct Endpoint;
    impl Endpoint {
        pub(crate) fn new(_role: Role) -> (Self, mpsc::Receiver<Outgoing>, mpsc::Receiver<Outgoing>) {
            let (_tx1, rx1) = mpsc::channel(1);
            let (_tx2, rx2) = mpsc::channel(1);
            (Self, rx1, rx2)
        }
        pub(crate) fn set_file_limiter(&self, _limiter: Arc<crate::features::transfer_rate::Limiter>) {}
        pub(crate) fn on_output(&self, _cb: Arc<dyn Fn() + Send + Sync>) {}
        pub(crate) fn host_policy(&self, _token: u64, _enabled: bool, _screens: Vec<Screen>) {}
        pub(crate) fn receive(&self, _packet: &[u8]) -> Result<()> {
            Ok(())
        }
        pub(crate) fn enable(&self, _enabled: bool) {}
        pub(crate) fn pointer_owned(&self) -> bool {
            false
        }
        pub(crate) fn close(&self) {}
    }
    pub(crate) mod controller {
        use anyhow::Result;
        use std::sync::Arc;
        use webrtc::data_channel::RTCDataChannel;
        #[derive(Clone, Default)]
        pub(crate) struct Controller;
        impl Controller {
            pub(crate) fn set_file_limiter(
                &self,
                _rate: Arc<crate::features::transfer_rate::Limiter>,
            ) {
            }
            pub(crate) fn bind(&self, _channel: &Arc<RTCDataChannel>) {}
            pub(crate) fn enable(&self, _enabled: bool) {}
            pub(crate) fn close(&self, _channel: &Arc<RTCDataChannel>) {}
            pub(crate) fn receive(
                &self,
                _channel: &Arc<RTCDataChannel>,
                _bytes: &[u8],
                _bulk: bool,
            ) -> Result<()> {
                Ok(())
            }
        }
    }
}
pub(crate) mod file_transfer;
pub(crate) mod host;
pub(crate) mod network_control;
pub mod network_proxy;
pub(crate) mod port_mapping;
pub(crate) mod remote_cursor;
pub(crate) mod remote_input;
#[cfg(not(target_os = "android"))]
pub(crate) mod remote_upgrade;
#[cfg(target_os = "android")]
pub(crate) mod remote_upgrade {
    #[derive(Clone, Default)]
    pub(crate) struct RemoteUpgrade;
    impl RemoteUpgrade {
        pub(crate) fn receive(&self, _code: i32) {}
    }
    #[derive(Clone, Debug, Default)]
    pub(crate) struct Status;
    #[derive(Clone, Debug, Default)]
    pub(crate) struct Response;
    pub(crate) fn parse_response(_bytes: &[u8]) -> Option<Response> {
        None
    }
}
pub mod stream_control;
pub(crate) mod terminal;
pub(crate) mod transfer_rate;
pub(crate) mod viewing_settings;
#[cfg(not(target_os = "android"))]
pub(crate) mod window_atlas;
#[cfg(target_os = "android")]
pub(crate) mod window_atlas {
    pub(crate) mod client {
        use crate::features::stream_control::StreamControlHandle;
        use crate::media::ConnectionMediaProfile;
        use crate::transport::rtc::VideoTrackRegistry;
        use crate::transport::uu_kcp::UuKcpControl;
        use std::sync::{Arc, Weak};
        use webrtc::data_channel::RTCDataChannel;
        use webrtc::peer_connection::RTCPeerConnection;
        #[derive(Clone, Default)]
        pub(crate) struct AtlasClient;
        impl AtlasClient {
            pub(crate) fn active_track_index(&self) -> Option<i32> {
                None
            }
            pub(crate) fn attach_peer(
                &self,
                _connection: Weak<RTCPeerConnection>,
                _video_tracks: VideoTrackRegistry,
                _profile: ConnectionMediaProfile,
                _uu_kcp: UuKcpControl,
                _stream_control: StreamControlHandle,
            ) {
            }
            pub(crate) fn bind(&self, _channel: &Arc<RTCDataChannel>) {}
            pub(crate) fn receive(&self, _bytes: &[u8]) {}
            pub(crate) fn shutdown(&self) {}
            pub(crate) fn close(&self) {}
        }
    }
}
