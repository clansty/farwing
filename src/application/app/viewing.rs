//! Local connection identity before and after an assistance target is resolved.
use crate::account::edition::{DeviceKey, Edition};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum Key {
    Device(DeviceKey),
    Assistance(Edition, String),
}

pub(super) struct Session {
    pub edition: Edition,
    pub key: Key,
    pub generation: u64,
    pub device_id: Option<String>,
    pub alias: String,
    pub handle: crate::session::controller::windows::ViewerHandle,
    pub closing: bool,
}
impl Session {
    fn current_device(&self) -> Option<String> {
        self.handle
            .info()
            .and_then(|info| info.target)
            .map(|target| target.device_id)
            .or_else(|| self.device_id.clone())
    }
    pub fn current_device_key(&self) -> Option<DeviceKey> {
        self.current_device()
            .map(|id| DeviceKey::new(self.edition, id))
    }
    pub fn matches_device(&self, target: &DeviceKey) -> bool {
        self.edition == target.edition && self.current_device().as_deref() == Some(&target.id)
    }
    pub fn matches_key(&self, key: &Key) -> bool {
        match key {
            Key::Device(device_key) => self.matches_device(device_key),
            Key::Assistance(edition, _) => {
                self.edition == *edition
                    && self.key == *key
                    && self
                        .device_id
                        .as_ref()
                        .is_none_or(|old| self.current_device().as_ref() == Some(old))
            }
        }
    }
}
#[derive(Default)]
pub(super) struct Registry {
    pub active: Vec<Session>,
    pub opening: std::collections::BTreeMap<Key, Pending>,
}
pub(super) struct Pending {
    generation: u64,
    cancelled: bool,
}
impl Registry {
    pub fn has_viewers(&self) -> bool {
        !self.active.is_empty() || !self.opening.is_empty()
    }
    pub fn has_viewers_for(&self, edition: Edition) -> bool {
        self.active.iter().any(|s| s.edition == edition)
            || self.opening.keys().any(|k| k.edition() == edition)
    }
    pub fn begin(&mut self, key: Key, generation: u64) -> bool {
        if self.opening.contains_key(&key) || self.active.iter().any(|s| s.matches_key(&key)) {
            return false;
        }
        self.opening.insert(
            key,
            Pending {
                generation,
                cancelled: false,
            },
        );
        true
    }
    pub fn completed_open(&mut self, key: &Key, generation: u64) -> bool {
        if self
            .opening
            .get(key)
            .is_none_or(|pending| pending.generation != generation)
        {
            return false;
        }
        !self.opening.remove(key).unwrap().cancelled
    }
    pub fn for_device(&self, target: &DeviceKey) -> Option<&Session> {
        self.active.iter().find(|s| s.matches_device(target))
    }
    pub fn waits_for_device(&self, target: &DeviceKey) -> bool {
        self.active.iter().any(|s| s.matches_device(target))
            || self.opening.keys().any(|key| key.device() == Some(target))
    }
    pub fn stop_device(&mut self, target: &DeviceKey) {
        for (key, pending) in &mut self.opening {
            if key.device() == Some(target) {
                pending.cancelled = true;
            }
        }
        for session in &mut self.active {
            if session.matches_device(target) {
                session.handle.request_close();
                session.closing = true;
            }
        }
    }
    pub fn stop_edition(&mut self, edition: Edition) {
        for (key, pending) in &mut self.opening {
            if key.edition() == edition {
                pending.cancelled = true;
            }
        }
        for session in &mut self.active {
            if session.edition == edition {
                session.handle.request_close();
                session.closing = true;
            }
        }
    }
    pub fn stop_all(&mut self) {
        for pending in self.opening.values_mut() {
            pending.cancelled = true;
        }
        for session in &mut self.active {
            session.handle.request_close();
            session.closing = true;
        }
    }
    pub fn finished(
        &mut self,
    ) -> (
        Vec<(
            Edition,
            u64,
            String,
            std::result::Result<crate::session::controller::windows::ViewerEnd, String>,
        )>,
        Vec<DeviceKey>,
    ) {
        let mut finished = Vec::new();
        let mut switched_devices = Vec::new();
        self.active.retain_mut(|session| {
            if let Some(target) = session.handle.info().and_then(|info| info.target) {
                let device_key = DeviceKey::new(session.edition, target.device_id.clone());
                let switched = session
                    .device_id
                    .as_deref()
                    .is_some_and(|old| old != target.device_id);
                if switched {
                    switched_devices.push(device_key.clone());
                }
                if matches!(session.key, Key::Device(_)) || switched {
                    session.key = Key::Device(device_key);
                }
                session.device_id = Some(target.device_id);
                session.alias = target.alias;
            }
            if let Some(result) = session.handle.result() {
                finished.push((
                    session.edition,
                    session.generation,
                    session.alias.clone(),
                    result,
                ));
                false
            } else {
                true
            }
        });
        (finished, switched_devices)
    }
}
impl Key {
    pub fn new(
        edition: Edition,
        device: Option<&str>,
        assist: Option<&crate::account::assist::AssistRequest>,
    ) -> Option<Self> {
        device
            .map(|id| Self::Device(DeviceKey::new(edition, id)))
            .or_else(|| assist.map(|a| Self::Assistance(edition, a.connect_id.clone())))
    }
    pub fn edition(&self) -> Edition {
        match self {
            Self::Device(key) => key.edition,
            Self::Assistance(edition, _) => *edition,
        }
    }
    pub fn device(&self) -> Option<&DeviceKey> {
        match self {
            Self::Device(key) => Some(key),
            Self::Assistance(_, _) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_for_device_ignores_unresolved_assistance_opening() {
        let mut registry = Registry::default();
        let dev1 = DeviceKey::new(Edition::Domestic, "dev-1");
        let dev2 = DeviceKey::new(Edition::Domestic, "dev-2");
        assert!(registry.begin(Key::Assistance(Edition::Domestic, "assist-1".to_owned()), 1));
        assert!(!registry.waits_for_device(&dev1));

        assert!(registry.begin(Key::Device(dev1.clone()), 2));
        assert!(registry.waits_for_device(&dev1));
        assert!(!registry.waits_for_device(&dev2));
    }
}
