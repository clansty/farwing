use super::*;

#[cfg(windows)]
pub(super) struct AdminTerminalAuthDialog {
    edition: Edition,
    password: String,
    error: Option<String>,
    focus: bool,
}

#[cfg(windows)]
impl AdminTerminalAuthDialog {
    fn new(edition: Edition) -> Self {
        Self {
            edition,
            password: String::new(),
            error: None,
            focus: true,
        }
    }
}

#[cfg(windows)]
impl Drop for AdminTerminalAuthDialog {
    fn drop(&mut self) {
        unsafe {
            for b in self.password.as_bytes_mut() {
                std::ptr::write_volatile(b, 0);
            }
        }
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
        self.password.clear();
    }
}

impl DeviceCenterApp {
    pub(super) fn wol_setup_dialog_blocked_by_admin_auth(&mut self, ctx: &egui::Context) -> bool {
        #[cfg(windows)]
        {
            if self.center_ui.admin_terminal_auth.is_some() {
                self.admin_terminal_auth_dialog(ctx);
                return true;
            }
        }
        let _ = ctx;
        false
    }

    #[cfg(windows)]
    fn admin_terminal_auth_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.center_ui.admin_terminal_auth.take() else {
            return;
        };
        let mut keep_open = true;
        let mut submit = false;
        let mut cancel = false;
        egui::Modal::new(egui::Id::new("admin-terminal-auth-modal"))
            .frame(crate::ui::controls::dialog_frame())
            .show(ctx, |ui| {
                ui.set_min_width(360.0);
                ui.set_max_width(400.0);
                ui.label(RichText::new("验证 Windows 账户密码").strong().size(15.0));
                ui.add_space(6.0);
                ui.label(
                    RichText::new(
                        "当前设备正处于被控会话中。为防止远端静默提权，开启「允许管理员权限终端」需要验证当前 Windows 账户登录密码。",
                    )
                    .small()
                    .color(MUTED),
                );
                ui.add_space(10.0);
                let input = ui.add_sized(
                    [ui.available_width(), 30.0],
                    egui::TextEdit::singleline(&mut dialog.password)
                        .password(true)
                        .hint_text("输入当前 Windows 账户密码"),
                );
                if dialog.focus {
                    input.request_focus();
                    dialog.focus = false;
                }
                if input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    submit = true;
                }
                if let Some(err) = &dialog.error {
                    ui.add_space(6.0);
                    ui.colored_label(RED, err);
                }
                ui.add_space(12.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.add(crate::ui::controls::primary("验证并开启")).clicked() {
                        submit = true;
                    }
                    if ui.add(crate::ui::controls::secondary("取消")).clicked() {
                        cancel = true;
                    }
                });
            });
        if cancel {
            keep_open = false;
        } else if submit {
            if dialog.password.is_empty() {
                dialog.error = Some("请输入 Windows 账户密码".into());
                dialog.focus = true;
            } else {
                let mut pw = std::mem::take(&mut dialog.password);
                match crate::features::host::terminal::win_auth::verify_current_user_password(
                    &mut pw,
                ) {
                    crate::features::host::terminal::win_auth::UnlockOutcome::Verified
                    | crate::features::host::terminal::win_auth::UnlockOutcome::AlreadyUnlocked => {
                        keep_open = false;
                        let edition = dialog.edition;
                        if let Some(host) = self.edition_state(edition).host.clone() {
                            match host.set_terminal_admin_allowed(true) {
                                Ok(()) => self.save_host_settings(edition),
                                Err(error) => {
                                    self.status = StatusMessage::error(error.to_string());
                                }
                            }
                        }
                    }
                    crate::features::host::terminal::win_auth::UnlockOutcome::PasswordError => {
                        dialog.error = Some("Windows 账户密码错误".into());
                        dialog.focus = true;
                    }
                    crate::features::host::terminal::win_auth::UnlockOutcome::Unavailable(_) => {
                        dialog.error = Some(
                            "无法验证当前 Windows 账户密码，请断开被控连接后再开启".into(),
                        );
                        dialog.focus = true;
                    }
                }
            }
        }
        if keep_open {
            self.center_ui.admin_terminal_auth = Some(dialog);
        }
    }
    pub(super) fn notification_settings(&mut self, ui: &mut egui::Ui) {
        section(ui, "远程访问通知");
        let mut mode = self.notifications.mode;
        form_row(
            ui,
            "通知方式",
            "连接与文件传输状态；Windows 通知受系统通知和勿扰设置影响",
            |ui| {
                egui::ComboBox::from_id_salt("remote-notification-mode")
                    .width(238.)
                    .selected_text(mode.label())
                    .show_ui(ui, |ui| {
                        for item in super::super::notifications::Mode::ALL {
                            ui.selectable_value(&mut mode, item, item.label());
                        }
                    });
            },
        );
        if mode != self.notifications.mode {
            self.notifications.set_mode(mode);
        }
        if let Some(error) = &self.notifications.error {
            ui.label(egui::RichText::new(error).color(theme::AMBER));
            if ui.add(crate::ui::controls::secondary("重试通知")).clicked() {
                self.notifications.set_mode(mode);
            }
        }
        if ui
            .add_enabled(
                self.notifications.available(),
                crate::ui::controls::secondary("查看当前通知"),
            )
            .on_disabled_hover_text("当前没有待查看的被控通知")
            .clicked()
        {
            self.notifications.reopen();
        }
    }
    pub(super) fn save_host_settings(&mut self, edition: Edition) {
        let generation = self.edition_state(edition).login_generation;
        if self
            .worker
            .commands
            .send(GuiCommand::SaveHostSettings {
                edition,
                generation,
            })
            .is_err()
        {
            self.status = StatusMessage::error("设置服务已停止，请重新打开程序后确认被控设置");
        }
    }
    pub(super) fn host_settings(&mut self, ui: &mut egui::Ui, edition: Edition) {
        ui.add_enabled_ui(!self.maintenance_busy(), |ui| {
            self.host_settings_controls(ui, edition)
        });
    }
    fn host_access_settings(
        &mut self,
        ui: &mut egui::Ui,
        edition: Edition,
        host: &crate::features::host::Handle,
    ) {
        let guest = host.is_guest();
        let mut files = host.file_transfer_allowed();
        let mut ports = host.port_mapping_allowed();
        let mut power = host.power_allowed();
        let mut wol = host.wol_allowed();
        // 只有这台机器真能开 shell 时才允许；否则开关保留但禁用，并给出原因。
        let terminal_refusal = crate::features::host::terminal::unavailable();
        let terminal_supported = terminal_refusal.is_none();
        let mut terminal = host.terminal_allowed();
        let mut terminal_local = host.terminal_local_allowed();
        #[cfg(windows)]
        let mut terminal_admin = host.terminal_admin_allowed();
        #[cfg(not(windows))]
        let terminal_admin = false;
        #[cfg(windows)]
        let mut block_self = host.block_remote_self_control();
        #[cfg(not(windows))]
        let block_self = false;
        let mut clipboard = host.clipboard_settings();
        let before = (
            files,
            ports,
            power,
            wol,
            terminal,
            clipboard,
            terminal_local,
            terminal_admin,
            block_self,
        );
        let enabled = usize::from(clipboard.enabled)
            + usize::from(clipboard.enabled && clipboard.files)
            + if cfg!(windows) {
                usize::from(block_self)
            } else {
                0
            }
            + if guest {
                0
            } else {
                [
                    files,
                    ports,
                    power,
                    wol,
                    terminal && terminal_supported,
                    terminal_local && terminal_supported,
                    #[cfg(windows)]
                    (terminal && terminal_supported && terminal_admin),
                ]
                .into_iter()
                .filter(|v| *v)
                .count()
            };
        let total = if guest {
            2 + usize::from(cfg!(windows))
        } else {
            6 + usize::from(cfg!(windows))
                + usize::from(terminal_supported) * if cfg!(windows) { 3 } else { 2 }
        };
        let generation = self.edition_state(edition).login_generation;
        let id = egui::Id::new(("host-access-settings", edition, generation));
        let mut open = ui.data(|data| data.get_temp::<bool>(id).unwrap_or(false));
        form_row_content(
            ui,
            "访问权限",
            &format!("已开启 {enabled} / {total} 项"),
            |ui| {
                if ui
                    .add(crate::ui::controls::secondary(if open {
                        "收起"
                    } else {
                        "展开"
                    }))
                    .clicked()
                {
                    open = !open;
                }
            },
        );
        ui.data_mut(|data| data.insert_temp(id, open));
        if open {
            ui.add_space(4.0);
            crate::ui::controls::section_frame()
                .inner_margin(theme::DIALOG_MARGIN)
                .show(ui, |ui| {
                    ui.columns(if guest { 1 } else { 2 }, |columns| {
                        let ui = &mut columns[0];
                        ui.label(RichText::new("文件与剪贴板").strong());
                        if !guest {
                            crate::ui::controls::switch_row(ui, "文件浏览与传输", &mut files);
                        }
                        crate::ui::controls::switch_row(ui, "剪贴板同步", &mut clipboard.enabled);
                        ui.add_enabled_ui(clipboard.enabled, |ui| {
                            crate::ui::controls::switch_row(
                                ui,
                                "文件复制粘贴",
                                &mut clipboard.files,
                            )
                            .on_disabled_hover_text("请先开启剪贴板同步");
                        });
                        #[cfg(windows)]
                        crate::ui::controls::switch_row(
                            ui,
                            "禁止远端操作本程序窗口",
                            &mut block_self,
                        )
                        .on_hover_text(
                            "远程协助及开启敏感窗口保护时始终生效；开启后同账号远程连接也无法通过键鼠操作 OpenUUYC 窗口（本机物理操作不受影响）",
                        );
                        if !guest {
                            let ui = &mut columns[1];
                            ui.label(RichText::new("系统与网络").strong());
                            crate::ui::controls::switch_row(ui, "关机和重启", &mut power);
                            crate::ui::controls::switch_row(ui, "端口转发", &mut ports);
                            crate::ui::controls::switch_row(ui, "局域网唤醒协助", &mut wol);
                            if let Some(reason) = terminal_refusal {
                                ui.add_enabled(false, egui::Checkbox::new(&mut false, "终端"));
                                ui.label(RichText::new(reason).small().color(MUTED));
                            } else {
                                crate::ui::controls::switch_row(ui, "终端", &mut terminal);
                                ui.label(
                                    RichText::new("主控设备可以以当前用户身份在本机执行任意命令")
                                        .small()
                                        .color(MUTED),
                                );
                                // 终端下的第二道授权：只有终端本身开着时可用，
                                // 终端一关就随之失效。
                                ui.indent("host-terminal-local", |ui| {
                                    let mut shown = terminal_local && before.4;
                                    ui.add_enabled_ui(before.4 && terminal, |ui| {
                                        crate::ui::controls::switch_row(
                                            ui,
                                            "允许主控接入本机终端会话",
                                            &mut shown,
                                        )
                                        .on_disabled_hover_text("请先开启终端权限");
                                    });
                                    if before.4 && terminal {
                                        terminal_local = shown;
                                    }
                                    ui.label(
                                        RichText::new(if before.4 {
                                            "主控能看到并接管你在本机「终端会话」页或命令行里打开的 shell"
                                        } else {
                                            "先允许终端，才能打开这一项"
                                        })
                                        .small()
                                        .color(MUTED),
                                    );
                                    #[cfg(windows)]
                                    {
                                        let mut admin_shown = terminal_admin && before.4;
                                        ui.add_enabled_ui(before.4 && terminal, |ui| {
                                            crate::ui::controls::switch_row(
                                                ui,
                                                "允许管理员权限终端",
                                                &mut admin_shown,
                                            )
                                            .on_hover_text(
                                                "允许主控端在远程终端中按需开启管理员权限会话（需安装系统服务或以管理员身份运行本程序）",
                                            )
                                            .on_disabled_hover_text("请先开启终端权限");
                                        });
                                        if before.4 && terminal {
                                            terminal_admin = admin_shown;
                                        }
                                    }
                                });
                                let running = crate::features::host::terminal::running();
                                if running > 0 {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new(format!("终端会话：{running} 个运行中"))
                                                .small(),
                                        );
                                        if ui
                                            .add(crate::ui::controls::secondary("结束全部"))
                                            .clicked()
                                        {
                                            crate::features::host::terminal::end_all();
                                        }
                                    });
                                }
                            }
                        }
                    });
                });
            ui.add_space(theme::MENU_GROUP_GAP);
        }
        ui.separator();
        // A shell is the widest grant on this page: turning it on asks first,
        // and only the confirmation applies it.
        let confirm_id = egui::Id::new(("host-terminal-confirm", edition, generation));
        if terminal && !before.4 {
            terminal = false;
            ui.data_mut(|data| data.insert_temp(confirm_id, true));
        }
        if ui.data(|data| data.get_temp::<bool>(confirm_id).unwrap_or(false)) {
            match terminal_confirmation(ui.ctx()) {
                Some(true) => {
                    terminal = true;
                    ui.data_mut(|data| data.remove::<bool>(confirm_id));
                }
                Some(false) => ui.data_mut(|data| data.remove::<bool>(confirm_id)),
                None => {}
            }
        }
        // 让主控进本机用户自己的 shell 也要先问一次。
        let local_confirm_id =
            egui::Id::new(("host-terminal-local-confirm", edition, generation));
        if terminal_local && !before.6 {
            terminal_local = false;
            ui.data_mut(|data| data.insert_temp(local_confirm_id, true));
        }
        if ui.data(|data| data.get_temp::<bool>(local_confirm_id).unwrap_or(false)) {
            match terminal_local_confirmation(ui.ctx()) {
                Some(true) => {
                    terminal_local = true;
                    ui.data_mut(|data| data.remove::<bool>(local_confirm_id));
                }
                Some(false) => ui.data_mut(|data| data.remove::<bool>(local_confirm_id)),
                None => {}
            }
        }
        if !terminal {
            terminal_local = false;
            #[cfg(windows)]
            {
                terminal_admin = false;
            }
        }
        #[cfg(windows)]
        let terminal_admin_result = if terminal_admin != before.7 {
            if terminal_admin && host.status().session_active {
                self.center_ui.admin_terminal_auth = Some(AdminTerminalAuthDialog::new(edition));
                None
            } else {
                Some(host.set_terminal_admin_allowed(terminal_admin))
            }
        } else {
            None
        };
        let results = [
            (files != before.0).then(|| host.set_file_transfer_allowed(files)),
            (ports != before.1).then(|| host.set_port_mapping_allowed(ports)),
            (power != before.2).then(|| host.set_power_allowed(power)),
            (wol != before.3).then(|| host.set_wol_allowed(wol)),
            (terminal != before.4).then(|| host.set_terminal_allowed(terminal)),
            (terminal_local != before.6).then(|| host.set_terminal_local_allowed(terminal_local)),
            #[cfg(windows)]
            terminal_admin_result,
            #[cfg(windows)]
            (block_self != before.8).then(|| host.set_block_remote_self_control(block_self)),
            (clipboard != before.5).then(|| host.set_clipboard_settings(clipboard)),
        ];
        let mut changed = false;
        for result in results.into_iter().flatten() {
            match result {
                Ok(()) => changed = true,
                Err(error) => self.status = StatusMessage::error(error.to_string()),
            }
        }
        if changed {
            self.save_host_settings(edition);
        }
        let status = host.status();
        if let Some(error) = status.clipboard.error {
            ui.colored_label(RED, error);
        }
        if let Some(message) = status.power_message {
            ui.label(RichText::new(message).small().color(MUTED));
        }
    }
    /// 同账号设备的单独许可：总开关是默认值，这里只记住偏离它的选择。
    fn host_device_policies(
        &mut self,
        ui: &mut egui::Ui,
        edition: Edition,
        host: &crate::features::host::Handle,
    ) {
        use crate::features::host::policy::DevicePolicy;
        let state = self.edition_state(edition);
        let Some(devices) = state.devices.as_ref() else {
            return;
        };
        let policies = host.device_policies();
        let own = devices.current_device.device_id.clone();
        // 能当主控的不止「我的设备」：账号里的手机、平板、电视都会来连本机，
        // 设备详情页给出的也是同一份全集，这里不能只列一半。
        let mut seen = std::collections::BTreeSet::new();
        let mut candidates: Vec<(String, String)> = Vec::new();
        {
            let mut push = |device: &DeviceInfo| {
                if device.device_id != own && seen.insert(device.device_id.clone()) {
                    candidates.push((device.device_id.clone(), display_alias(device).to_owned()));
                }
            };
            for (_, device) in all_devices(devices) {
                push(device);
            }
            if let Some(catalog) = state.catalog.as_ref() {
                for (_, device) in catalog.groups.entries() {
                    push(device);
                }
            }
        }
        // 表里可能还留着已经不在账号里的设备，至少让它看得见、取消得掉。
        for device in policies.keys() {
            if seen.insert(device.clone()) {
                candidates.push((device.clone(), format!("已移除的设备 {device}")));
            }
        }
        if candidates.is_empty() {
            return;
        }
        let summary = if policies.is_empty() {
            "全部跟随上面的开关".to_owned()
        } else {
            format!("{} 台单独设置", policies.len())
        };
        let id = egui::Id::new(("host-device-policies", edition, state.login_generation));
        let mut open = ui.data(|data| data.get_temp::<bool>(id).unwrap_or(false));
        form_row(ui, "设备权限", &summary, |ui| {
            if ui
                .add(crate::ui::controls::secondary(if open {
                    "收起"
                } else {
                    "展开"
                }))
                .clicked()
            {
                open = !open;
            }
        });
        ui.data_mut(|data| data.insert_temp(id, open));
        // 总开关关着时这里就是白名单：只有被放行的设备能连，本机因此保持在线。
        if !host.allowed() {
            let allowed = policies
                .values()
                .filter(|p| **p == DevicePolicy::Allow)
                .count();
            ui.label(
                RichText::new(if allowed > 0 {
                    format!(
                        "「允许被控」已关闭：只有这 {allowed} 台设备能连本机，本机保持在线可被控"
                    )
                } else {
                    "「允许被控」已关闭：同账号设备一律连不进来（远程协助不受影响）".into()
                })
                .small()
                .color(MUTED),
            );
        }
        if !open {
            return;
        }
        crate::ui::controls::section_frame()
            .inner_margin(theme::DIALOG_MARGIN)
            .show(ui, |ui| {
                for (device, alias) in candidates {
                    let current = policies.get(&device).copied().unwrap_or_default();
                    let mut selected = current;
                    ui.horizontal(|ui| {
                        ui.add(egui::Label::new(alias).truncate())
                            .on_hover_text(&device);
                        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                            egui::ComboBox::from_id_salt(("host-device-policy", &device))
                                .width(160.0)
                                .selected_text(selected.label())
                                .show_ui(ui, |ui| {
                                    for item in DevicePolicy::ALL {
                                        ui.selectable_value(&mut selected, item, item.label());
                                    }
                                });
                        });
                    });
                    if selected != current {
                        match host.set_device_policy(&device, selected) {
                            Ok(()) => self.save_host_settings(edition),
                            Err(error) => self.status = StatusMessage::error(error.to_string()),
                        }
                    }
                }
            });
    }
    fn host_settings_controls(&mut self, ui: &mut egui::Ui, edition: Edition) {
        section(ui, "被控设置");
        let generation = self.edition_state(edition).login_generation;
        let host = self.edition_state(edition).host.clone();
        let mut allowed = host.as_ref().is_some_and(|h| h.allowed());
        form_row(
            ui,
            "允许被控",
            "新设备默认是否可以控制本机；关掉后只有下方单独设为「允许」的设备能连",
            |ui| {
                if ui
                    .add_enabled_ui(host.is_some(), |ui| {
                        crate::ui::controls::switch(ui, &mut allowed)
                    })
                    .inner
                    .changed()
                    && let Some(host) = host.as_ref()
                {
                    host.set_allowed(allowed);
                    self.save_host_settings(edition);
                }
            },
        );
        if let Some(host) = host.as_ref() {
            self.host_device_policies(ui, edition, host);
            self.host_access_settings(ui, edition, host);
            #[cfg(windows)]
            {
                let wp = host.assistance.window_protection();
                let saving = host.status().saving;
                let scope = if wp.apply_to_all_sessions {
                    "全部连接生效"
                } else {
                    "仅远程协助生效"
                };
                let subtitle = if wp.enabled && !wp.processes.is_empty() {
                    format!(
                        "{scope} · 已保护 {} 个进程 · {}",
                        wp.processes.len(),
                        wp.style.label()
                    )
                } else if wp.enabled {
                    format!("已开启（{scope}），请添加需保护的进程")
                } else if !wp.processes.is_empty() {
                    format!("未启用 · 已选 {} 个进程（{scope}）", wp.processes.len())
                } else {
                    "遮罩所选敏感进程的远程画面，并拦截其远程键鼠与剪贴板传出".into()
                };
                form_row(ui, "敏感窗口保护", &subtitle, |ui| {
                    if ui
                        .add_enabled(!saving, crate::ui::controls::secondary("管理窗口"))
                        .clicked()
                    {
                        self.open_window_protection(edition);
                    }
                });
            }
            if !host.is_guest() {
                self.wol_setup_entry(ui, edition);
            }
        }
        let status = host.as_ref().map(|host| host.status()).unwrap_or_default();

        let message = if status.message.is_empty() {
            "已禁止被控"
        } else {
            &status.message
        };
        let message = if status.saving {
            format!("{message} · 正在保存设置…")
        } else {
            message.to_owned()
        };
        let action = if status.session_active {
            Some("断开连接")
        } else if allowed && !status.ready && status.error.is_some() {
            Some("重试")
        } else {
            None
        };
        if crate::ui::controls::status_row(
            ui,
            &message,
            if status.connected { GREEN } else { MUTED },
            action,
        ) && let Some(host) = host
        {
            if status.session_active {
                host.disconnect();
            } else {
                host.retry();
            }
        }
        for (source, error) in [
            ("host-settings-error", status.settings_error),
            ("host-session-error", status.error),
        ] {
            // Service maintenance intentionally stops the resident endpoint;
            // its temporary polling failure is not a settings failure.
            if self.maintenance_busy() {
                crate::ui::controls::clear_notice(ui.ctx(), (source, edition, generation));
                continue;
            }
            crate::ui::controls::observe_notice(
                ui.ctx(),
                (source, edition, generation),
                &format!("{}被控设置", edition.label()),
                crate::ui::controls::DialogIcon::Error,
                error.as_deref(),
            );
        }
        ui.ctx().request_repaint_after(Duration::from_millis(250));
    }

    pub(super) fn host_media_settings(&mut self, ui: &mut egui::Ui) {
        let active_hosts: Vec<(Edition, crate::features::host::Handle)> = self
            .enabled_editions()
            .into_iter()
            .filter_map(|ed| self.edition_state(ed).host.clone().map(|h| (ed, h)))
            .collect();
        let primary_host = self
            .edition_state(self.center_ui.settings_edition)
            .host
            .clone()
            .or_else(|| active_hosts.first().map(|(_, h)| h.clone()));
        let Some(host) = primary_host else {
            return;
        };
        if active_hosts.iter().any(|(_, h)| h.request_audio_devices()) {
            for (edition, h) in &active_hosts {
                let generation = self.edition_state(*edition).login_generation;
                if self
                    .worker
                    .commands
                    .send(GuiCommand::RefreshHostAudioDevices {
                        edition: *edition,
                        generation,
                    })
                    .is_err()
                {
                    h.audio_devices_failed();
                }
            }
        }
        ui.add_enabled_ui(!self.maintenance_busy(), |ui| {
            section(ui, "画面与声音");
            let inventory = host.audio_devices();
            let mut quality = host.audio_quality();
            let mut quality_changed = false;
            form_row(
                ui,
                "桌面声音音质",
                "控制本机发送的桌面声音，修改立即生效",
                |ui| {
                    quality_changed = crate::ui::controls::audio_quality(ui, &mut quality);
                },
            );
            if quality_changed {
                for (edition, h) in &active_hosts {
                    match h.set_audio_quality(quality) {
                        Ok(()) => self.save_host_settings(*edition),
                        Err(error) => self.status = StatusMessage::error(error.to_string()),
                    }
                }
            }
            let original_defaults = host.audio_defaults();
            let mut selected_defaults = original_defaults;
            form_row(
                ui,
                "默认音频设备",
                "调整为虚拟设备，断开后恢复；修改立即生效",
                |ui| {
                    egui::ComboBox::from_id_salt("host-audio-defaults")
                        .width(238.0)
                        .selected_text(selected_defaults.label())
                        .show_ui(ui, |ui| {
                            for choice in crate::features::host::audio::DefaultDevices::ALL {
                                ui.selectable_value(&mut selected_defaults, choice, choice.label());
                            }
                        });
                },
            );
            if selected_defaults != original_defaults {
                for (edition, h) in &active_hosts {
                    match h.set_audio_defaults(selected_defaults) {
                        Ok(()) => self.save_host_settings(*edition),
                        Err(error) => self.status = StatusMessage::error(error.to_string()),
                    }
                }
            }
            if let Some(error) = host.status().microphone.routing_error {
                ui.colored_label(RED, error);
            }
            let original_device = host.audio_device();
            let mut selected_device = original_device.clone();
            let selected_name = match original_device.as_ref() {
                None => "跟随系统默认".to_owned(),
                Some(device) => inventory
                    .devices
                    .iter()
                    .find(|d| d.id == device.id)
                    .map(|d| d.name.clone())
                    .unwrap_or_else(|| {
                        if inventory.updated.is_some() && inventory.error.is_none() {
                            format!("{}（未连接）", device.name)
                        } else {
                            device.name.clone()
                        }
                    }),
            };
            form_row(ui, "声音采集设备", "切换后立即生效", |ui| {
                egui::ComboBox::from_id_salt("host-audio-device")
                    .width(238.0)
                    .truncate()
                    .selected_text(&selected_name)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut selected_device, None, "跟随系统默认");
                        for device in &inventory.devices {
                            ui.push_id(&device.id, |ui| {
                                let chosen =
                                    selected_device.as_ref().is_some_and(|d| d.id == device.id);
                                if ui.selectable_label(chosen, &device.name).clicked() {
                                    selected_device = Some(device.clone());
                                }
                            });
                        }
                        if let Some(device) = original_device.as_ref()
                            && !inventory.devices.iter().any(|d| d.id == device.id)
                        {
                            ui.add_enabled(false, egui::Label::new(&selected_name));
                        }
                        if let Some(error) = &inventory.error {
                            ui.colored_label(RED, error);
                        } else if inventory.pending && inventory.updated.is_none() {
                            ui.label("正在读取设备…");
                        } else if inventory.devices.is_empty() {
                            ui.label("暂无可用播放设备");
                        }
                    });
            });
            if selected_device != original_device {
                for (edition, h) in &active_hosts {
                    match h.set_audio_device(selected_device.clone()) {
                        Ok(()) => self.save_host_settings(*edition),
                        Err(error) => self.status = StatusMessage::error(error.to_string()),
                    }
                }
            }
            use crate::features::host::{EncoderCodec, EncoderMode, EncodingSettings};
            let original = host.encoding_settings();
            let mut selected = original;
            let capabilities = host.capabilities();
            let available = |settings: EncodingSettings| {
                settings.validate().is_ok()
                    && capabilities
                        .as_ref()
                        .is_none_or(|caps| caps.codecs.iter().any(|cap| settings.accepts(cap)))
            };
            form_row(
                ui,
                "编码格式",
                if selected.codec == EncoderCodec::Automatic {
                    "主控未指定时使用；重连后生效"
                } else {
                    "已固定，可在高级限制中调整"
                },
                |ui| {
                    if selected.codec != EncoderCodec::Automatic {
                        ui.label(selected.codec.label());
                    } else {
                        egui::ComboBox::from_id_salt("host-codec-preferred")
                            .width(238.)
                            .selected_text(selected.preferred_codec.label())
                            .show_ui(ui, |ui| {
                                for codec in crate::media::CodecPreference::PREFERRED {
                                    ui.selectable_value(
                                        &mut selected.preferred_codec,
                                        codec,
                                        codec.label(),
                                    );
                                }
                            });
                    }
                },
            );
            form_row(
                ui,
                "编码器",
                "不可用时自动回退；重连后生效",
                |ui| {
                    if selected.mode == EncoderMode::Software {
                        ui.label("仅软件编码");
                    } else {
                        self.media_inventory
                            .draw(ui, "host-encoder-gpu", &mut selected.gpu, true);
                    }
                },
            );
            #[cfg(windows)]
            {
                let tier1_direct = {
                    static TIER1: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
                    *TIER1.get_or_init(crate::platform::display::direct_display::tier1_supported)
                };
                if tier1_direct {
                    form_row(
                        ui,
                        "物理屏隔离接管",
                        "当前 Windows 版本原生支持显示器专用化，关闭显示屏与超级屏时将自动接管隔离的物理屏显示独立画面",
                        |ui| {
                            ui.label(RichText::new("已自动启用（系统原生）").color(GREEN));
                        },
                    );
                    let dd_status = host.status().direct_display;
                    if dd_status.tier == 1 {
                        ui.label(
                            RichText::new(format!(
                                "当前状态：已通过系统原生专用化接管 {} 台物理显示器",
                                dd_status.target_count
                            ))
                            .small()
                            .color(GREEN),
                        );
                    } else if let Some(note) = dd_status.note {
                        ui.label(RichText::new(note).small().color(theme::AMBER));
                    }
                }
            }
            #[cfg(windows)]
            let hags_auto = crate::platform::windows::gpu_scheduling::nvidia_hags_active();
            #[cfg(not(windows))]
            let hags_auto = false;
            form_row(
                ui,
                "GPU 调度",
                if selected.gpu_compatibility {
                    "遇到显卡驱动冻结时使用；重连后生效"
                } else if hags_auto {
                    "检测到 NVIDIA + Windows HAGS，将自动使用兼容调度避免驱动抢占；重连后生效"
                } else {
                    "改善游戏满载时的串流流畅度；重连后生效"
                },
                |ui| {
                    egui::ComboBox::from_id_salt("host-gpu-scheduling")
                        .width(238.)
                        .selected_text(if selected.gpu_compatibility {
                            "兼容优先"
                        } else {
                            "流畅优先（推荐）"
                        })
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut selected.gpu_compatibility,
                                false,
                                "流畅优先（推荐）",
                            );
                            ui.selectable_value(
                                &mut selected.gpu_compatibility,
                                true,
                                "兼容优先",
                            )
                            .on_hover_text("降低 GPU 调度优先级以兼容部分显卡驱动，游戏满载时可能降低串流流畅度。");
                        });
                },
            );
            let restriction = super::super::media_preferences::limits_title(
                selected.mode,
                (selected.codec != EncoderCodec::Automatic).then(|| selected.codec.label()),
            );
            egui::CollapsingHeader::new(restriction)
                .id_salt("host-codec-limits")
                .show(ui, |ui| {
                    form_row(ui, "编码方式", "", |ui| {
                        egui::ComboBox::from_id_salt("host-encoder-mode")
                            .width(238.)
                            .selected_text(selected.mode.label())
                            .show_ui(ui, |ui| {
                                for mode in EncoderMode::ALL {
                                    let ok = available(EncodingSettings { mode, ..selected });
                                    ui.add_enabled_ui(ok, |ui| {
                                        ui.selectable_value(
                                            &mut selected.mode,
                                            mode,
                                            mode.label(),
                                        )
                                        .on_disabled_hover_text(
                                            "当前格式限制或本机显卡能力不支持此编码方式",
                                        );
                                    });
                                }
                            });
                    });
                    form_row(ui, "格式限制", "", |ui| {
                        egui::ComboBox::from_id_salt("host-encoder-codec")
                            .width(238.)
                            .selected_text(if selected.codec == EncoderCodec::Automatic {
                                "不限制"
                            } else {
                                selected.codec.label()
                            })
                            .show_ui(ui, |ui| {
                                for codec in EncoderCodec::ALL {
                                    let ok = available(EncodingSettings { codec, ..selected });
                                    ui.add_enabled_ui(ok, |ui| {
                                        ui.selectable_value(
                                            &mut selected.codec,
                                            codec,
                                            if codec == EncoderCodec::Automatic {
                                                "不限制"
                                            } else {
                                                codec.label()
                                            },
                                        )
                                        .on_disabled_hover_text(
                                            "当前编码方式或本机显卡能力不支持此格式",
                                        );
                                    });
                                }
                            });
                    });
                });
            if selected != original {
                for (edition, h) in &active_hosts {
                    match h.set_encoding_settings(selected) {
                        Ok(()) => self.save_host_settings(*edition),
                        Err(error) => self.status = StatusMessage::error(error.to_string()),
                    }
                }
            }
        });
    }
}

/// Asks before the controller may run a shell here: `Some(true)` to allow,
/// `Some(false)` to leave it off, `None` while the dialog is still open.
///
/// 「允许主控接入本机终端会话」的确认，形式与 [`terminal_confirmation`] 相同。
fn terminal_local_confirmation(ctx: &egui::Context) -> Option<bool> {
    let mut decision = None;
    let response = egui::Modal::new(egui::Id::new("host-terminal-local-confirm"))
        .frame(crate::ui::controls::dialog_frame())
        .show(ctx, |ui| {
            ui.set_width(410.0);
            if crate::ui::controls::dialog_header(
                ui,
                "允许主控接入本机终端会话？",
                crate::ui::controls::DialogIcon::Warning,
                true,
            ) {
                decision = Some(false);
            }
            ui.label(
                "主控设备能看到并接管你在本机打开的终端会话，包括屏幕内容和之后输入的一切，\
                 也能在这些会话里输入命令、改名或结束它们。只在信任的设备上开启。",
            );
            let (accept, dismiss) = crate::ui::controls::dialog_actions(
                ui,
                Some(crate::ui::controls::DialogAction::new("允许接入").danger(true)),
                Some("取消"),
            );
            if accept {
                decision = Some(true);
            } else if dismiss {
                decision = Some(false);
            }
        });
    if decision.is_none() && response.should_close() {
        decision = Some(false);
    }
    decision
}

fn terminal_confirmation(ctx: &egui::Context) -> Option<bool> {
    let mut decision = None;
    let response = egui::Modal::new(egui::Id::new("host-terminal-confirm"))
        .frame(crate::ui::controls::dialog_frame())
        .show(ctx, |ui| {
            ui.set_width(410.0);
            if crate::ui::controls::dialog_header(
                ui,
                "允许终端？",
                crate::ui::controls::DialogIcon::Warning,
                true,
            ) {
                decision = Some(false);
            }
            ui.label(
                "已授权的主控设备将可以以当前用户身份在本机打开命令行，执行任意命令，\
                 读取和修改这个用户能访问的所有文件。只在信任的设备上开启。",
            );
            let (accept, dismiss) = crate::ui::controls::dialog_actions(
                ui,
                Some(crate::ui::controls::DialogAction::new("允许终端").danger(true)),
                Some("取消"),
            );
            if accept {
                decision = Some(true);
            } else if dismiss {
                decision = Some(false);
            }
        });
    if decision.is_none() && response.should_close() {
        decision = Some(false);
    }
    decision
}
