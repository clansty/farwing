//! 终端主控：从这台设备连到对端的 `CT_TERMINAL`（连接 `kind = 8`）。
//!
//! 对被控端来说主控只开了一条数据连接；这一条连接里可以同时列会话、
//! 开多个 shell，并把本机终端窗口逐个接上去。协议帧定义在
//! [`protocol`]，被控端的处理器也共用同一份。

#[cfg(not(target_os = "android"))]
pub(crate) mod cli;
#[cfg(not(target_os = "android"))]
pub(crate) mod client;
#[cfg(target_os = "android")]
pub(crate) mod client {
    use std::sync::Arc;
    use webrtc::data_channel::RTCDataChannel;
    #[derive(Default)]
    pub(crate) struct Transport;
    impl Transport {
        pub(crate) fn attach_channel(&self, _channel: &Arc<RTCDataChannel>) {}
        pub(crate) fn bind(&self, _channel: &Arc<RTCDataChannel>) {}
        pub(crate) fn handle_message(&self, _data: &[u8]) {}
        pub(crate) fn handle_close(&self) {}
        pub(crate) fn receive(&self, _bytes: &[u8]) {}
        pub(crate) fn close(&self) {}
        pub(crate) fn wake(&self) {}
    }
}
#[cfg(not(target_os = "android"))]
pub(crate) mod launch;
pub(crate) mod protocol;
#[cfg(not(target_os = "android"))]
pub(crate) mod relay;
#[cfg(not(target_os = "android"))]
pub(crate) mod service;
#[cfg(not(target_os = "android"))]
pub(crate) mod tty;
