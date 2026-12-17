use super::*;
use crate::account::power::PowerAction;

pub(super) struct PowerConfirmation {
    edition: Edition,
    device: DeviceInfo,
    action: PowerAction,
    generation: u64,
    /// 只有重启会用到：重新上线后自动发起远程连接。
    auto_connect: bool,
}

impl DeviceCenterApp {
    pub(super) fn begin_power(&mut self, edition: Edition, device: DeviceInfo, action: PowerAction) {
        if let Err(error) = self.power_available(edition, &device, action) {
            self.status = StatusMessage::warning(error.to_string());
            return;
        }
        let generation = self.edition_state(edition).login_generation;
        self.center_ui.power = Some(PowerConfirmation {
            edition,
            device,
            action,
            generation,
            auto_connect: false,
        });
    }

    pub(super) fn power_confirmation(&mut self, ctx: &egui::Context) {
        let Some(mut confirm) = self.center_ui.power.take() else {
            return;
        };
        let state = self.edition_state(confirm.edition);
        if confirm.generation != state.login_generation || state.logout_pending {
            return;
        }
        let key = DeviceKey::new(confirm.edition, &confirm.device.device_id);
        let mut commit = false;
        let mut cancel = false;
        let issue = self
            .power_available(confirm.edition, &confirm.device, confirm.action)
            .err();
        let response = egui::Modal::new(egui::Id::new("device-power-confirmation"))
            .frame(dialog_frame()).show(ctx, |ui| {
                ui.set_width(450.0_f32.min(ctx.content_rect().width() - 60.0));
                cancel = crate::ui::controls::dialog_header(ui, &format!("{}这台设备？", confirm.action.label()), crate::ui::controls::DialogIcon::Warning, true);
                ui.add(egui::Label::new(RichText::new(display_alias(&confirm.device)).strong()).wrap());
                ui.label(RichText::new(&confirm.device.device_id).monospace().color(MUTED));
                if self.dual_enabled() {
                    ui.label(
                        RichText::new(format!("{} · {}", confirm.edition.label(), confirm.edition.brand_name()))
                            .small()
                            .color(MUTED),
                    );
                }
                ui.label(format!("{} · {}", confirm.device.platform_label(), confirm.device.status_label()));
                ui.add_space(12.0);
                match confirm.action {
                    PowerAction::Wake => { ui.label("发送远程唤醒请求，随后等待设备上线。需要远端已配置网络唤醒。"); }
                    PowerAction::Shutdown | PowerAction::Reboot => {
                        ui.colored_label(AMBER, "请确保已保存远端工作；未保存的应用可能被强制关闭，所有远控连接将断开。");
                        if confirm.device.participant_count() > 0 {
                            ui.label(format!("设备当前有 {} 个远控参与者。", confirm.device.participant_count()));
                        }
                        if self.viewer_for_device(&key).is_some() {
                            ui.label("本程序会先结束当前观看并释放控制按键，再发送电源请求。");
                        }
                    }
                }
                if confirm.action == PowerAction::Reboot {
                    ui.add_space(10.0);
                    ui.checkbox(&mut confirm.auto_connect, "上线后自动连接");
                    ui.label(RichText::new("观察到设备离线后重新上线，自动发起远程连接。").small().color(MUTED));
                }
                if let Some(issue) = &issue { ui.colored_label(AMBER, issue.to_string()); }
                let (accept, dismiss) = crate::ui::controls::dialog_actions(ui, Some(crate::ui::controls::DialogAction::new(&format!("确认{}", confirm.action.label())).enabled(issue.is_none()).danger(confirm.action != PowerAction::Wake)), Some("取消"));
                commit = accept;
                cancel |= dismiss;
            });
        if commit {
            // 先记下「上线后自动连接」的约定，交不出去（队列满了/后台没了）就作废。
            self.power_auto_connect = confirm.auto_connect.then(|| key.clone());
            self.queue_mutation(DeviceMutation::Power {
                edition: confirm.edition,
                device: confirm.device,
                action: confirm.action,
            });
            if !self.edition_state(confirm.edition).mutation_pending {
                self.power_auto_connect = None;
            }
        } else if !cancel && !response.should_close() {
            self.center_ui.power = Some(confirm);
        }
    }

    pub(super) fn power_results(&mut self, ui: &mut egui::Ui) {
        let mut dismiss = Vec::new();
        for (id, progress) in &mut self.power_progress {
            let edition_state = &self.editions[id.edition.index()];
            let generation = progress.generation;
            if edition_state.logout_pending || generation != edition_state.login_generation {
                crate::ui::controls::clear_notice(
                    ui.ctx(),
                    ("device-power-waiting", generation, id.edition, id.id.as_str()),
                );
                crate::ui::controls::clear_notice(
                    ui.ctx(),
                    ("device-power-done", generation, id.edition, id.id.as_str()),
                );
                continue;
            }
            if progress.waiting {
                if progress.hidden {
                    continue;
                }
                let message = format!(
                    "{} · {}\n已等待 {} 秒",
                    display_alias(&progress.device),
                    progress.message,
                    progress.elapsed()
                );
                match crate::ui::controls::observe_notice_action(
                    ui.ctx(),
                    ("device-power-waiting", generation, id.edition, id.id.as_str()),
                    "设备电源操作",
                    crate::ui::controls::DialogIcon::Waiting,
                    Some(&message),
                    "停止等待",
                ) {
                    Some(true) => dismiss.push((id.clone(), generation)),
                    Some(false) => progress.hidden = true,
                    None => {}
                }
            } else {
                crate::ui::controls::clear_notice(
                    ui.ctx(),
                    ("device-power-waiting", generation, id.edition, id.id.as_str()),
                );
                let message = format!("{} · {}", display_alias(&progress.device), progress.message);
                if crate::ui::controls::observe_notice_dismissed(
                    ui.ctx(),
                    ("device-power-done", generation, id.edition, id.id.as_str()),
                    "设备电源操作",
                    crate::ui::controls::DialogIcon::Info,
                    Some(&message),
                ) {
                    dismiss.push((id.clone(), generation));
                }
            }
        }
        for (id, generation) in dismiss {
            self.power_progress.remove(&id);
            crate::ui::controls::clear_notice(
                ui.ctx(),
                ("device-power-waiting", generation, id.edition, id.id.as_str()),
            );
            crate::ui::controls::clear_notice(
                ui.ctx(),
                ("device-power-done", generation, id.edition, id.id.as_str()),
            );
        }
    }
}
