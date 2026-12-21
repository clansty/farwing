use super::*;
impl DeviceCenterApp {
    pub(in crate::application::app) fn open_file_transfer(&mut self, key: DeviceKey) {
        let state = self.edition_state(key.edition);
        if state.logout_pending {
            return;
        }
        let Some(device) = state
            .devices
            .as_ref()
            .and_then(|list| list.my_binded_devices.iter().find(|d| d.device_id == key.id))
            .cloned()
        else {
            return;
        };
        let generation = state.login_generation;
        if self
            .worker
            .commands
            .send(GuiCommand::Files {
                edition: key.edition,
                generation,
                device,
                options: self.media,
            })
            .is_err()
        {
            self.status = StatusMessage::error("设备后台服务已停止");
        } else {
            self.record_device_connected(&key);
        }
    }
    /// 用 FUSE 把远端文件系统挂到本地临时目录（仅 Linux）。
    #[cfg(target_os = "linux")]
    pub(in crate::application::app) fn mount_file_transfer_fuse(&mut self, key: DeviceKey) {
        let state = self.edition_state(key.edition);
        if state.logout_pending {
            return;
        }
        let Some(device) = state
            .devices
            .as_ref()
            .and_then(|list| list.my_binded_devices.iter().find(|d| d.device_id == key.id))
            .cloned()
        else {
            return;
        };
        let generation = state.login_generation;
        self.fuse_busy = true;
        if self
            .worker
            .commands
            .send(GuiCommand::FuseMount {
                edition: key.edition,
                generation,
                device,
                options: self.media,
            })
            .is_err()
        {
            self.fuse_busy = false;
            self.status = StatusMessage::error("设备后台服务已停止");
        } else {
            self.record_device_connected(&key);
        }
    }
    /// 结束当前的 FUSE 挂载（仅 Linux）。非模态：点了就直接卸。
    #[cfg(target_os = "linux")]
    pub(in crate::application::app) fn unmount_file_transfer_fuse(&mut self, edition: Edition) {
        let generation = self.edition_state(edition).login_generation;
        self.fuse_busy = true;
        if self
            .worker
            .commands
            .send(GuiCommand::FuseUnmount {
                edition,
                generation,
            })
            .is_err()
        {
            self.fuse_busy = false;
            self.status = StatusMessage::error("设备后台服务已停止");
        }
    }
    pub(in crate::application::app) fn open_port_mapping(&mut self, key: DeviceKey) {
        let state = self.edition_state(key.edition);
        if state.logout_pending {
            return;
        }
        let Some(device) = state
            .devices
            .as_ref()
            .and_then(|list| list.my_binded_devices.iter().find(|d| d.device_id == key.id))
            .cloned()
        else {
            return;
        };
        let generation = state.login_generation;
        if self
            .worker
            .commands
            .send(GuiCommand::Ports {
                edition: key.edition,
                generation,
                device,
                options: self.media,
            })
            .is_err()
        {
            self.status = StatusMessage::error("设备后台服务已停止");
        } else {
            self.record_device_connected(&key);
        }
    }
}
