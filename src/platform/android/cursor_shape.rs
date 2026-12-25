use anyhow::{Result, bail};

#[derive(Clone, Copy, Debug)]
pub(crate) struct Pointer {
    pub handle: usize,
    pub showing: bool,
    pub position: Option<(i32, i32)>,
}

pub(crate) struct Shape {
    pub width: u32,
    pub height: u32,
    pub hotspot: [u32; 2],
    pub rgba: Vec<u8>,
    pub kind: i32,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Image {
    pub width: u32,
    pub height: u32,
    pub hotspot: [u32; 2],
    pub kind: i32,
    pub png: String,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Snapshot {
    pub showing: bool,
    pub position: Option<(i32, i32)>,
    pub image: Option<Image>,
}

#[derive(Default)]
pub(crate) struct Sampler;
impl Sampler {
    pub fn new() -> Result<Self> {
        Ok(Self)
    }
    pub fn sample(&mut self) -> Result<Snapshot> {
        Ok(Snapshot {
            showing: false,
            position: None,
            image: None,
        })
    }
}

pub(crate) fn pointer() -> Result<Pointer> {
    Ok(Pointer {
        handle: 0,
        showing: false,
        position: None,
    })
}

pub(crate) fn shape(_handle: usize) -> Result<Shape> {
    bail!("Android 无桌面光标形状")
}
