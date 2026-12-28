//! 设备详情页的远端终端入口。
use crate::account::edition::Edition;

impl super::DeviceCenterApp {
    pub(super) fn start_terminal_service(
        &mut self,
        edition: Edition,
        device: crate::account::api::DeviceInfo,
    ) {
        let state = self.edition_state(edition);
        if state.logout_pending || state.mutation_pending {
            return;
        }
        let generation = state.login_generation;
        if self
            .worker
            .commands
            .send(super::GuiCommand::Terminal {
                edition,
                generation,
                device,
            })
            .is_err()
        {
            self.status = super::StatusMessage::error("设备后台服务已停止");
        }
    }

    /// 在系统终端里打开 CLI，让它经控制中心的终端服务接入对端。
    /// `session` 为 None 表示新建一个 shell 再接入；`shell` 仅在新建时生效。
    pub(super) fn launch_remote_terminal(
        &mut self,
        edition: Edition,
        target: &str,
        session: Option<u32>,
        shell: Option<&str>,
        elevated: bool,
    ) {
        let exe = match std::env::current_exe() {
            Ok(exe) => exe,
            Err(error) => {
                self.status = super::StatusMessage::error(format!("找不到当前程序路径：{error}"));
                return;
            }
        };
        let mut args = vec![
            exe.into_os_string(),
            "terminal".into(),
            "--edition".into(),
            edition.code().into(),
            "--device-id".into(),
            target.into(),
            "--via-gui".into(),
        ];
        match session {
            Some(handle) => args.push(handle.to_string().into()),
            None => {
                args.push("--new".into());
                if elevated {
                    args.push("--elevated".into());
                }
                if let Some(shell) = shell.filter(|s| !s.is_empty()) {
                    args.push("--shell".into());
                    args.push(shell.into());
                }
            }
        }
        if let Err(error) = crate::features::terminal::launch::open(args) {
            self.status = super::StatusMessage::error(format!("{error:#}"));
        } else {
            self.record_device_connected(&crate::account::edition::DeviceKey::new(edition, target));
        }
    }
}
