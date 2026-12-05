//! Windows 单应用窗口 GPU 图集采集与输入注入底层实现。
pub(crate) mod capturer;
pub(crate) mod catalog;
pub(crate) mod input;
pub(crate) mod packer;
pub(crate) mod wgc;

pub(crate) use capturer::AtlasCapturer;
pub(crate) use input::WindowInputActor;
