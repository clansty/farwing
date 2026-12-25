use crate::protocol::capability::DisplayCapability;

pub(crate) fn capabilities(fallback_fps: u32) -> Vec<DisplayCapability> {
    let snap = super::agent::display();
    vec![DisplayCapability {
        id: 0,
        fps: snap.fps.max(fallback_fps).max(30),
        kind: 0,
        hdr: 0,
    }]
}

pub(crate) fn monitor_is_hdr(_monitor: isize) -> bool {
    false
}
