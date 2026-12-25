//! Android 单屏显示拓扑与恢复桩（字段与 Linux 后端严格对齐）。
use crate::media::LocalDisplayInfo;
use anyhow::Result;

pub(crate) use crate::media::capture::source_id;

pub(crate) mod direct_display {
    use anyhow::Result;
    use serde::{Deserialize, Serialize};

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub(crate) struct SpecializedTargetRecord {
        pub identity: String,
        pub adapter: u64,
        pub target: u32,
    }
    pub(crate) fn tier1_supported() -> bool {
        false
    }
    pub(crate) fn recover_persisted(_records: &[SpecializedTargetRecord]) -> Result<()> {
        Ok(())
    }
}

pub(crate) mod virtual_driver {
    use anyhow::{Result, bail};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) struct Output {
        pub adapter: u64,
        pub target: u32,
    }
    #[derive(Clone, Copy, Debug)]
    pub(crate) struct Watchdog {
        pub timeout: u32,
    }
    pub(crate) fn already_removed(_error: &anyhow::Error) -> bool {
        true
    }
    pub(crate) struct Driver;
    impl Driver {
        pub(crate) fn device_instance() -> Result<String> {
            bail!("Android 被控端没有虚拟显示驱动")
        }
        pub fn open() -> Result<Self> {
            bail!("Android 被控端不支持虚拟显示器驱动")
        }
        pub(crate) fn add(
            &self,
            _id: uuid::Uuid,
            _width: u32,
            _height: u32,
            _hz: u32,
        ) -> Result<Output> {
            bail!("Android 被控端不支持虚拟显示器驱动")
        }
        pub(crate) fn remove(&self, _id: uuid::Uuid) -> Result<()> {
            Ok(())
        }
        pub(crate) fn render_adapter(&self, _adapter: u64) -> Result<()> {
            Ok(())
        }
        pub fn watchdog(&mut self) -> Result<Watchdog> {
            Ok(Watchdog { timeout: 0 })
        }
        pub fn ping(&mut self) -> Result<()> {
            Ok(())
        }
    }
}

pub(crate) mod compositor {
    use anyhow::Result;
    pub(crate) fn ensure_available() -> Result<()> {
        Ok(())
    }
    pub(crate) fn set_mode(
        _name: &str,
        _width: u32,
        _height: u32,
        _hz: Option<u32>,
    ) -> Result<bool> {
        Ok(false)
    }
}

pub(crate) mod recovery {
    use anyhow::Result;

    pub(crate) struct Handle;
    pub(crate) struct Serial;
    impl Serial {
        pub fn acquire() -> Result<Self> {
            Ok(Self)
        }
    }
    pub(crate) fn current_birth() -> Result<u64> {
        Ok(0)
    }
    pub(crate) fn owner_alive(_pid: u32, _created: u64) -> Result<bool> {
        Ok(false)
    }
    pub(crate) fn parent(_pid: u32, _created: u64) -> Result<Handle> {
        Ok(Handle)
    }
    pub(crate) fn exited(_handle: &Handle, _timeout: u32) -> Result<bool> {
        Ok(true)
    }
    pub(crate) fn start_guard(_token: &str) -> Result<()> {
        Ok(())
    }
    pub(crate) fn ready(_token: &str) -> Result<()> {
        Ok(())
    }
}

pub(crate) mod topology {
    use anyhow::Result;
    use serde::{Deserialize, Serialize};

    #[derive(Debug, thiserror::Error)]
    #[error("Android 屏幕模式不可修改")]
    pub(crate) struct ModeTestRejected;

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub(crate) struct Mode {
        pub width: u32,
        pub height: u32,
        pub hz: u32,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) struct Dpi {
        pub current: u32,
        pub recommended: u32,
        pub supported: Vec<u32>,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    #[allow(dead_code)]
    pub(crate) enum VirtualProvider {
        Uu,
        OpenUuyc,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) struct Target {
        pub identity: String,
        pub name: String,
        pub source: String,
        pub adapter: u64,
        pub adapter_path: String,
        pub target: u32,
        pub source_adapter: u64,
        pub source_id: u32,
        pub active: bool,
        pub available: bool,
        pub virtual_provider: Option<VirtualProvider>,
        pub modes: Vec<Mode>,
        pub preferred_mode: Option<(u32, u32)>,
        pub dpi: Option<Dpi>,
    }

    impl Target {
        pub(crate) fn set_resolution(
            &self,
            _width: u32,
            _height: u32,
            _active: impl Fn() -> bool,
        ) -> Result<()> {
            Err(ModeTestRejected.into())
        }
        pub(crate) fn set_dpi(&self, _requested: u32, _active: impl Fn() -> bool) -> Result<()> {
            Ok(())
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub(crate) struct SavedTarget {
        pub identity: String,
        pub source_group: String,
        pub left: i32,
        pub top: i32,
        pub width: u32,
        pub height: u32,
        pub rotation: i32,
        pub refresh_numerator: u32,
        pub refresh_denominator: u32,
        pub scan_line_ordering: i32,
    }

    #[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
    pub(crate) struct SavedTopology {
        pub targets: Vec<SavedTarget>,
    }

    impl SavedTopology {
        pub(crate) fn apply(&self) -> Result<Vec<String>> {
            Ok(Vec::new())
        }
    }

    #[derive(Clone, Debug)]
    pub(crate) struct Monitor {
        pub identity: String,
        pub name: String,
        pub left: i32,
        pub top: i32,
        pub width: u32,
        pub height: u32,
        pub hz: Option<u32>,
        pub primary: bool,
    }

    pub(crate) fn identity(name: &str) -> String {
        name.to_owned()
    }
    pub(crate) fn output_name(id: &str) -> &str {
        id
    }
    pub(crate) fn is_gen_failure(_error: &anyhow::Error) -> bool {
        false
    }

    #[derive(Clone, Debug)]
    pub(crate) struct Topology {
        target: Target,
        fps: u32,
        width: u32,
        height: u32,
        rotation: i32,
    }

    impl Topology {
        pub(crate) fn xwayland(&self) -> bool {
            false
        }
        pub(crate) fn query_active_or_empty() -> Result<Self> {
            Self::query(true)
        }
        pub(crate) fn query(_active_only: bool) -> Result<Self> {
            let snap = super::super::agent::display();
            let target = Target {
                identity: "android-default".into(),
                name: "Android Screen".into(),
                source: "android-0".into(),
                adapter: 0,
                adapter_path: String::new(),
                target: 0,
                source_adapter: 0,
                source_id: 0,
                active: true,
                available: true,
                virtual_provider: None,
                modes: vec![Mode {
                    width: snap.width,
                    height: snap.height,
                    hz: snap.fps,
                }],
                preferred_mode: Some((snap.width, snap.height)),
                dpi: None,
            };
            Ok(Self {
                target,
                fps: snap.fps,
                width: snap.width,
                height: snap.height,
                rotation: snap.rotation as i32,
            })
        }
        pub(crate) fn snapshot(&self) -> Result<SavedTopology> {
            Ok(SavedTopology {
                targets: vec![SavedTarget {
                    identity: self.target.identity.clone(),
                    source_group: "android".into(),
                    left: 0,
                    top: 0,
                    width: self.width,
                    height: self.height,
                    rotation: self.rotation,
                    refresh_numerator: self.fps,
                    refresh_denominator: 1,
                    scan_line_ordering: 0,
                }],
            })
        }
        pub(crate) fn metadata(&self) -> Result<Vec<Target>> {
            Ok(vec![self.target.clone()])
        }
        pub(crate) fn targets(&self) -> Result<Vec<Target>> {
            Ok(vec![self.target.clone()])
        }
        pub(crate) fn monitors(&self) -> Vec<Monitor> {
            vec![Monitor {
                identity: self.target.identity.clone(),
                name: self.target.name.clone(),
                left: 0,
                top: 0,
                width: self.width,
                height: self.height,
                hz: Some(self.fps),
                primary: true,
            }]
        }
        pub(crate) fn apply(&self) -> Result<Vec<String>> {
            Ok(Vec::new())
        }
        pub(crate) fn revalidate(&self) -> Result<Self> {
            Self::query(true)
        }
        pub(crate) fn set_dpi(&self, _requested: u32, _active: impl Fn() -> bool) -> Result<()> {
            Ok(())
        }
        pub(crate) fn set_resolution(
            &self,
            _source: &str,
            _width: u32,
            _height: u32,
            _fps: u32,
        ) -> Result<()> {
            Ok(())
        }
    }

    pub(crate) fn modes(_source: &str) -> Result<Vec<Mode>> {
        let snap = super::super::agent::display();
        Ok(vec![Mode {
            width: snap.width,
            height: snap.height,
            hz: snap.fps,
        }])
    }
}

pub(crate) fn compositor_layout() -> Option<std::sync::Arc<crate::platform::CompositorLayout>> {
    None
}
pub(crate) fn compositor_layout_soon() -> Option<std::sync::Arc<crate::platform::CompositorLayout>> {
    None
}

pub fn detect_local_display() -> Result<LocalDisplayInfo> {
    let snap = super::agent::display();
    Ok(LocalDisplayInfo {
        width: snap.width,
        height: snap.height,
        refresh_hz: snap.fps.max(30),
    })
}

pub(crate) fn local_display_dimensions() -> Vec<(u32, u32)> {
    let snap = super::agent::display();
    vec![(snap.width, snap.height)]
}
