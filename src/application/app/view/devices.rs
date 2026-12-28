//! Shared device-list presentation. Selection and actions always use device IDs.
use super::*;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Filter {
    #[default]
    All,
    Online,
    Offline,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Sort {
    #[default]
    Name,
    Recent,
}

impl Sort {
    fn label(self) -> &'static str {
        match self {
            Self::Name => "名称排序",
            Self::Recent => "最近连接",
        }
    }
}

fn default_online_first() -> bool {
    true
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(super) struct SortConfig {
    pub(super) sort: Sort,
    #[serde(default = "default_online_first")]
    pub(super) online_first: bool,
}

impl Default for SortConfig {
    fn default() -> Self {
        Self {
            sort: Sort::Name,
            online_first: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct SavedSortConfig {
    mine: SortConfig,
    management: SortConfig,
}

fn sort_config_path() -> anyhow::Result<std::path::PathBuf> {
    Ok(crate::platform::paths::require_local_app_data()?
        .join("OpenUUYC")
        .join("device-list-preferences.json"))
}

pub(super) fn load_sort_configs() -> [SortConfig; 2] {
    let path = match sort_config_path() {
        Ok(path) => path,
        Err(error) => {
            tracing::warn!(?error, "无法确定设备列表偏好路径");
            return [SortConfig::default(); 2];
        }
    };
    match load_sort_configs_from(&path) {
        Ok(configs) => configs,
        Err(error) => {
            tracing::warn!(?error, path = %path.display(), "读取设备列表偏好失败，使用默认排序");
            [SortConfig::default(); 2]
        }
    }
}

fn load_sort_configs_from(path: &std::path::Path) -> anyhow::Result<[SortConfig; 2]> {
    use anyhow::Context;
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok([SortConfig::default(); 2]);
        }
        Err(error) => return Err(error.into()),
    };
    let saved: SavedSortConfig =
        serde_json::from_slice(&bytes).context("读取设备列表排序设置失败")?;
    Ok([saved.mine, saved.management])
}

fn save_sort_configs(configs: [SortConfig; 2]) {
    let path = match sort_config_path() {
        Ok(path) => path,
        Err(error) => {
            tracing::warn!(?error, "无法确定设备列表偏好路径");
            return;
        }
    };
    if let Err(error) = save_sort_configs_to(&path, configs) {
        tracing::warn!(?error, path = %path.display(), "保存设备列表排序设置失败");
    }
}

fn save_sort_configs_to(path: &std::path::Path, configs: [SortConfig; 2]) -> anyhow::Result<()> {
    use anyhow::Context;
    use std::io::Write;
    let parent = path.parent().context("设备列表排序设置目录无效")?;
    std::fs::create_dir_all(parent)?;
    let temporary = parent.join(format!(
        ".device-list-preferences-{}.tmp",
        uuid::Uuid::new_v4()
    ));
    let payload = SavedSortConfig {
        mine: configs[0],
        management: configs[1],
    };
    let result = (|| -> anyhow::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temporary)?;
        file.write_all(&serde_json::to_vec_pretty(&payload)?)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temporary, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result.context("保存设备列表排序设置失败")
}

#[derive(Default)]
pub(super) struct ListUi {
    search: String,
    filter: Filter,
    edition: Option<Edition>,
    sort: SortConfig,
    /// 选中的标签，全部命中才显示；一个都没选就是不过滤。
    tags: Vec<String>,
}

impl ListUi {
    pub(super) fn with_sort(sort: SortConfig) -> Self {
        Self {
            sort,
            ..Self::default()
        }
    }

    pub(super) fn clear_tags(&mut self) {
        self.tags.clear();
    }
    /// 点标签按钮：已选中的再点一下就是取消；没选过的，如果它和已选标签还有共同的设备
    /// 就叠加过滤，否则叠起来必定是空列表，那就把已选的全清掉、只留这一个。
    fn click_tag(&mut self, tag: &str, rows: Option<&[Entry]>, store: Option<&tags::Store>) {
        if let Some(index) = self.tags.iter().position(|existing| existing == tag) {
            self.tags.remove(index);
            return;
        }
        // 清单还没读回来时无从判断有没有交集，按新增处理。
        let has_overlap = match rows {
            Some(rows) if !self.tags.is_empty() => rows.iter().any(|entry| {
                let tag_key = entry.edition.tag_key(&entry.device.device_id);
                let device_tags = store.map_or(&[][..], |store| store.tags(&tag_key));
                std::iter::once(tag)
                    .chain(self.tags.iter().map(String::as_str))
                    .all(|wanted| device_tags.iter().any(|existing| existing == wanted))
            }),
            _ => true,
        };
        if !has_overlap {
            self.tags.clear();
        }
        self.tags.push(tag.to_owned());
    }
}

struct Entry {
    edition: Edition,
    device: DeviceInfo,
    group: usize,
    current: bool,
    viewing: bool,
    own_session: bool,
    connect_issue: Option<String>,
    takeover: bool,
    has_ports: bool,
    transfer_issue: Option<&'static str>,
    transferring: bool,
    port_issue: Option<&'static str>,
    port_running: bool,
    terminal_issue: Option<&'static str>,
    app_windows_active: bool,
    power_items: Vec<(crate::account::power::PowerAction, Option<String>)>,
    status: crate::application::app::device_status::DeviceStatus,
    last_connected_at: u64,
}

impl Entry {
    fn key(&self) -> DeviceKey {
        DeviceKey::new(self.edition, &self.device.device_id)
    }

    fn tag_key(&self) -> String {
        self.edition.tag_key(&self.device.device_id)
    }

    fn has_menu(&self) -> bool {
        self.viewing || self.has_ports || !self.power_items.is_empty()
    }
}

enum Action {
    Details,
    Connect,
    Audio,
    AppWindows,
    DisconnectAppWindows,
    Files,
    #[cfg(target_os = "linux")]
    FuseMount,
    Ports,
    Terminal,
    Power(crate::account::power::PowerAction),
}

impl DeviceCenterApp {
    pub(super) fn devices_page(&mut self, ui: &mut egui::Ui) {
        self.device_list(ui, false);
    }
    pub(super) fn management_page(&mut self, ui: &mut egui::Ui) {
        self.device_list(ui, true);
    }

    /// 设备行上的标签及数量。已选中但当前没有设备的标签也留着，否则就没法取消。
    fn tag_counts(
        &self,
        rows: Option<&[Entry]>,
        selected: &[String],
    ) -> std::collections::BTreeMap<String, usize> {
        let mut counts: std::collections::BTreeMap<String, usize> = Default::default();
        let Some(store) = self.tags.as_ref() else {
            return counts;
        };
        for entry in rows.into_iter().flatten() {
            for tag in store.tags(&entry.tag_key()) {
                *counts.entry(tag.clone()).or_default() += 1;
            }
        }
        for tag in selected {
            counts.entry(tag.clone()).or_default();
        }
        counts
    }

    /// 详情页那个输入框的文本。换设备时先把上一台的草稿落盘，再按存储里的值重建。
    pub(super) fn tag_draft(&mut self, key: &DeviceKey) -> &mut String {
        let tag_key = key.edition.tag_key(&key.id);
        if !self.tag_draft.as_ref().is_some_and(|draft| draft.id == tag_key) {
            self.flush_tag_draft();
            let text = self
                .tags
                .as_ref()
                .map(|store| store.tags(&tag_key).join(" "))
                .unwrap_or_default();
            self.tag_draft = Some(TagDraft { id: tag_key, text });
        }
        &mut self
            .tag_draft
            .as_mut()
            .expect("草稿刚刚建好")
            .text
    }

    /// 把草稿写回标签存储。文字没变就不写，免得每次失焦都落一次盘。
    pub(super) fn flush_tag_draft(&mut self) {
        let Some(draft) = self.tag_draft.take() else {
            return;
        };
        let parsed = tags::parse(&draft.text);
        let Some(store) = self.tags.as_mut() else {
            return;
        };
        if parsed.as_slice() == store.tags(&draft.id) {
            return;
        }
        if let Err(error) = store.set(&draft.id, parsed) {
            self.status = StatusMessage::error(format!("保存标签失败：{error:#}"));
        }
    }

    pub(super) fn open_tag_sync(&mut self) {
        if let Some(store) = self.tags.as_mut()
            && store.sync_dir().is_some()
        {
            store.reload();
        }
        let draft = self
            .tags
            .as_ref()
            .and_then(|store| store.sync_dir())
            .map(|dir| dir.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.tag_sync = Some(draft);
    }

    fn device_entries(&self, management: bool) -> Option<Vec<Entry>> {
        let mut raw_devices = Vec::new();
        let mut any_source_ready = false;
        for edition in self.enabled_editions() {
            let state = self.edition_state(edition);
            if management {
                if let Some(catalog) = state.catalog.as_ref() {
                    any_source_ready = true;
                    raw_devices.extend(catalog.groups.desktop_devices.iter().map(|d| (edition, d, 0)));
                    raw_devices.extend(catalog.groups.mobile_devices.iter().map(|d| (edition, d, 1)));
                    raw_devices.extend(catalog.groups.tv_devices.iter().map(|d| (edition, d, 2)));
                }
            } else if let Some(devices) = state.devices.as_ref() {
                any_source_ready = true;
                raw_devices.extend(
                    all_devices(devices)
                        .filter(|(_, d)| self.show_in_watching_list(edition, d))
                        .map(|(_, d)| (edition, d, 0)),
                );
            }
        }
        if !any_source_ready {
            return None;
        }
        Some(
            raw_devices
                .into_iter()
                .map(|(edition, device, group)| {
                    let state = self.edition_state(edition);
                    let controller_id = state
                        .devices
                        .as_ref()
                        .map(|list| list.current_device.device_id.as_str())
                        .unwrap_or("");
                    let id = device.device_id.as_str();
                    let key = DeviceKey::new(edition, id);
                    let own_session = self.viewer_for_device(&key).is_some();
                    let connect_issue = self.viewer_action_issue(&key, device);
                    let current = state
                        .catalog
                        .as_ref()
                        .is_some_and(|c| c.groups.current_device_id == id);
                    let has_ports = state.devices.as_ref().is_some_and(|list| {
                        list.my_binded_devices.iter().any(|d| {
                            d.device_id == id
                                && d.device_id != list.current_device.device_id
                                && matches!(d.platform, 1 | 4)
                        })
                    });
                    let controllable_online =
                        device.is_connected() && device.controllable && device.controlled_support;
                    let transfer_issue = if state.logout_pending {
                        Some("正在退出账号")
                    } else if !controllable_online {
                        Some("设备需要在线且允许连接")
                    } else {
                        None
                    };
                    let transferring = has_ports
                        && !controller_id.is_empty()
                        && crate::features::file_transfer::service::is_transferring(
                            edition,
                            controller_id,
                            id,
                        );
                    let port_service = if has_ports && !controller_id.is_empty() {
                        crate::features::port_mapping::service::status(edition, controller_id, id)
                    } else {
                        None
                    };
                    let port_issue = if state.logout_pending {
                        Some("正在退出账号")
                    } else if port_service.is_none() && !controllable_online {
                        Some("设备需要在线且允许连接")
                    } else {
                        None
                    };
                    let port_running = port_service.as_ref().is_some_and(|s| s.enabled);
                    let app_windows_active = !controller_id.is_empty()
                        && crate::features::window_atlas::service::is_active(
                            edition,
                            controller_id,
                            id,
                        );
                    let terminal_issue = if state.logout_pending {
                        Some("正在退出账号")
                    } else if state.mutation_pending {
                        Some("正在处理设备操作")
                    } else if !controllable_online {
                        Some("设备需要在线且允许连接")
                    } else {
                        None
                    };
                    let owned = state
                        .catalog
                        .as_ref()
                        .is_some_and(|c| c.groups.entries().any(|(_, d)| d.device_id == id));
                    // 完整设备清单尚未返回时仍按远端电脑占位，避免菜单突然增减。
                    let has_power = (owned || has_ports)
                        && !current
                        && id != controller_id
                        && matches!(device.platform, 1 | 4);
                    let power_items = if has_power {
                        let actions: &[crate::account::power::PowerAction] =
                            if device.is_connected() {
                                &[
                                    crate::account::power::PowerAction::Reboot,
                                    crate::account::power::PowerAction::Shutdown,
                                ]
                            } else {
                                &[crate::account::power::PowerAction::Wake]
                            };
                        actions
                            .iter()
                            .copied()
                            .map(|action| {
                                (
                                    action,
                                    self.power_available(edition, device, action)
                                        .err()
                                        .map(|e| e.to_string()),
                                )
                            })
                            .collect()
                    } else {
                        Vec::new()
                    };
                    let tag_key = edition.tag_key(id);
                    let last_connected_at = self
                        .tags
                        .as_ref()
                        .map_or(0, |store| store.last_connected_at(&tag_key));
                    Entry {
                        edition,
                        device: device.clone(),
                        group,
                        current,
                        viewing: !management && self.is_viewing_target(edition, id),
                        own_session,
                        connect_issue,
                        takeover: self.needs_takeover(edition, device),
                        has_ports,
                        transfer_issue,
                        transferring,
                        port_issue,
                        port_running,
                        terminal_issue,
                        app_windows_active,
                        power_items,
                        status: self.device_status(&key, device),
                        last_connected_at,
                    }
                })
                .collect(),
        )
    }

    fn device_list(&mut self, ui: &mut egui::Ui, management: bool) {
        let dual = self.dual_enabled();
        let rows = self.device_entries(management);
        let index = usize::from(management);
        if !dual {
            self.center_ui.device_lists[index].edition = None;
        }
        let edition_filter = if dual {
            self.center_ui.device_lists[index].edition
        } else {
            None
        };
        let edition_filtered_rows: Option<Vec<&Entry>> = rows.as_ref().map(|r| {
            r.iter()
                .filter(|e| edition_filter.is_none_or(|ed| e.edition == ed))
                .collect()
        });
        let total_count = rows.as_ref().map_or(0, Vec::len);
        let domestic_count = rows
            .as_ref()
            .map_or(0, |r| r.iter().filter(|e| e.edition == Edition::Domestic).count());
        let intl_count = rows.as_ref().map_or(0, |r| {
            r.iter()
                .filter(|e| e.edition == Edition::International)
                .count()
        });
        let count = edition_filtered_rows.as_ref().map_or(0, Vec::len);
        let online = edition_filtered_rows
            .as_ref()
            .map_or(0, |r| r.iter().filter(|e| e.device.is_connected()).count());
        let offline = edition_filtered_rows.as_ref().map_or(0, |r| {
            r.iter()
                .filter(|e| e.device.status == "DISCONNECTED")
                .count()
        });
        let refresh_pending = self
            .enabled_editions()
            .into_iter()
            .any(|e| self.edition_state(e).refresh_pending);
        let any_logout_pending = self.any_logout_pending();
        let refreshed_at = self
            .enabled_editions()
            .into_iter()
            .filter_map(|e| self.edition_state(e).refreshed_at)
            .max();
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(
                    RichText::new(self.center_ui.page.title())
                        .size(crate::ui::theme::TITLE)
                        .strong(),
                );
                ui.label(
                    RichText::new(if management {
                        "账号中的电脑、手机、平板与电视"
                    } else {
                        "选择电脑，开始远程连接"
                    })
                    .color(MUTED),
                );
            });
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                let response = ui.add_enabled(
                    !refresh_pending && !any_logout_pending,
                    crate::ui::controls::secondary(if refresh_pending {
                        "刷新中…"
                    } else {
                        "刷新设备"
                    }),
                );
                if response.clicked() {
                    self.request_refresh(None);
                }
                if let Some(at) = refreshed_at {
                    response
                        .on_hover_text(format!("上次状态更新于 {} 秒前", at.elapsed().as_secs()));
                }
                if ui.button("数据同步").clicked() {
                    self.open_tag_sync();
                }
                if !management {
                    self.active_view(ui);
                }
            });
        });
        ui.add_space(20.0);
        let state = &mut self.center_ui.device_lists[index];
        let sort_before = state.sort;
        ui.horizontal(|ui| {
            let width = (ui.available_width() - 284.0).max(140.0);
            ui.add_sized(
                [width, theme::CONTROL_HEIGHT],
                singleline_input(&mut state.search).hint_text("搜索设备名称、ID、系统或版本"),
            );
            if ui
                .add_enabled(
                    !state.search.is_empty(),
                    crate::ui::controls::quiet_button("清除")
                        .min_size(vec2(56.0, theme::CONTROL_HEIGHT)),
                )
                .clicked()
            {
                state.search.clear();
            }
            egui::ComboBox::from_id_salt(("device-sort", index))
                .width(108.0)
                .selected_text(state.sort.sort.label())
                .show_ui(ui, |ui| {
                    for sort in [Sort::Name, Sort::Recent] {
                        ui.selectable_value(&mut state.sort.sort, sort, sort.label());
                    }
                });
            ui.checkbox(&mut state.sort.online_first, "在线优先");
        });
        if state.sort != sort_before {
            let configs = [
                self.center_ui.device_lists[0].sort,
                self.center_ui.device_lists[1].sort,
            ];
            save_sort_configs(configs);
        }
        ui.add_space(8.0);
        // 状态、版本与标签同一行；标签多的账号这里会自然折到第二行。
        let active_tags = self.center_ui.device_lists[index].tags.clone();
        let tag_counts = self.tag_counts(rows.as_deref(), &active_tags);
        let tag_rows = rows.as_deref();
        let tag_store = self.tags.as_ref();
        let state = &mut self.center_ui.device_lists[index];
        ui.horizontal_wrapped(|ui| {
            if dual {
                for (target, label, n) in [
                    (None, "全部版本", total_count),
                    (Some(Edition::Domestic), "国内版", domestic_count),
                    (Some(Edition::International), "国际版", intl_count),
                ] {
                    ui.selectable_value(&mut state.edition, target, format!("{label}  {n}"));
                }
                ui.add_space(8.0);
            }
            for (filter, label, n) in [
                (Filter::All, "全部", count),
                (Filter::Online, "在线", online),
                (Filter::Offline, "离线", offline),
            ] {
                ui.selectable_value(&mut state.filter, filter, format!("{label}  {n}"));
            }
            if !tag_counts.is_empty() {
                ui.add_space(8.0);
                for (tag, n) in &tag_counts {
                    let picked = state.tags.contains(tag);
                    if ui
                        .selectable_label(picked, format!("#{tag}  {n}"))
                        .clicked()
                    {
                        state.click_tag(tag, tag_rows, tag_store);
                    }
                }
                if !state.tags.is_empty() && ui.button("清除标签").clicked() {
                    state.clear_tags();
                }
            }
        });
        let query = state.search.trim().to_lowercase();
        let filter = state.filter;
        let edition_filter = if dual { state.edition } else { None };
        let sort = state.sort;
        ui.add_space(16.0);
        self.alert(ui);
        let catalog_error = self
            .enabled_editions()
            .into_iter()
            .filter_map(|e| {
                self.edition_state(e)
                    .catalog_error
                    .as_deref()
                    .map(|err| format!("{}：{err}", e.label()))
            })
            .collect::<Vec<_>>();
        let catalog_error_text = (!catalog_error.is_empty()).then(|| catalog_error.join("；"));
        crate::ui::controls::observe_notice(
            ui.ctx(),
            "catalog-error",
            "设备清单未更新",
            crate::ui::controls::DialogIcon::Warning,
            catalog_error_text.as_deref().filter(|_| management),
        );
        let Some(mut rows) = rows else {
            self.empty_state(ui, "正在读取设备清单…", None);
            return;
        };
        // 芯片行里可能刚被点掉一个标签，取最新的一次。
        let selected_tags = self.center_ui.device_lists[index].tags.clone();
        let store = self.tags.as_ref();
        rows.retain(|e| {
            let d = &e.device;
            let tags = store.map_or(&[][..], |store| store.tags(&e.tag_key()));
            let visible = match filter {
                Filter::All => true,
                Filter::Online => d.is_connected(),
                Filter::Offline => d.status == "DISCONNECTED",
            };
            visible
                && edition_filter.is_none_or(|ed| e.edition == ed)
                && selected_tags
                    .iter()
                    .all(|wanted| tags.iter().any(|tag| tag == wanted))
                && (query.is_empty()
                    || [
                        display_alias(d),
                        &d.device_id,
                        &d.platform_label(),
                        &d.version_name,
                        e.edition.label(),
                        e.edition.brand_name(),
                    ]
                    .iter()
                    .any(|value| value.to_lowercase().contains(&query))
                    || tags.iter().any(|tag| tag.to_lowercase().contains(&query)))
        });
        rows.sort_by(|a, b| compare_entries(a, b, sort));
        if rows.is_empty() {
            let clear_filters = self.empty_state(
                ui,
                if total_count == 0 {
                    "暂无设备"
                } else {
                    "没有符合条件的设备"
                },
                (total_count > 0).then_some("清除搜索和筛选"),
            );
            if clear_filters {
                let state = &mut self.center_ui.device_lists[index];
                state.search.clear();
                state.filter = Filter::All;
                state.edition = None;
                state.clear_tags();
            }
            return;
        }
        let mut picked = None;
        let popup_open_before = egui::Popup::is_any_open(ui.ctx());
        crate::ui::controls::page_scroll(("device-list", index)).show(ui, |ui| {
            let groups = ["电脑", "手机 / 平板", "电视"];
            for (group, title) in groups.iter().enumerate() {
                let entries = rows.iter().filter(|e| e.group == group).collect::<Vec<_>>();
                if entries.is_empty() {
                    continue;
                }
                if management {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(*title).strong().color(MUTED));
                        ui.label(
                            RichText::new(entries.len().to_string())
                                .small()
                                .color(MUTED),
                        );
                    });
                    ui.add_space(6.0);
                }
                for entry in entries {
                    let key = entry.key();
                    let selected = self.selected_device.as_ref() == Some(&key);
                    let tags = store.map(|store| store.tags(&entry.tag_key()));
                    if let Some(action) = ui
                        .push_id((entry.edition, &entry.device.device_id), |ui| {
                            row(
                                ui,
                                entry,
                                dual,
                                selected,
                                tags,
                                &mut self.center_ui.wallpapers,
                                popup_open_before,
                            )
                        })
                        .inner
                    {
                        picked = Some((key, action));
                    }
                    ui.add_space(6.0);
                }
                ui.add_space(12.0);
            }
        });
        if let Some((key, action)) = picked {
            let edition = key.edition;
            match action {
                Action::Details => self.open_details(key),
                Action::Connect => {
                    self.selected_device = Some(key);
                    self.start_viewer();
                }
                Action::Audio => {
                    self.selected_device = Some(key);
                    self.start_viewer_mode(LaunchMode::AudioOnly);
                }
                Action::AppWindows => {
                    self.selected_device = Some(key.clone());
                    if let Some(device) = self.detail_device(&key).cloned() {
                        let already_active = self
                            .edition_state(edition)
                            .devices
                            .as_ref()
                            .is_some_and(|list| {
                                crate::features::window_atlas::service::is_active(
                                    edition,
                                    &list.current_device.device_id,
                                    &key.id,
                                )
                            });
                        let need_takeover = !already_active && self.needs_takeover(edition, &device);
                        if !need_takeover {
                            self.open_details(key.clone());
                            self.center_ui.open_atlas_popup = Some(key);
                        }
                        self.start_app_windows_with_takeover(edition, device, None);
                    }
                }
                Action::DisconnectAppWindows => {
                    self.disconnect_app_windows(&key);
                }
                Action::Files => self.open_file_transfer(key),
                #[cfg(target_os = "linux")]
                Action::FuseMount => self.mount_file_transfer_fuse(key),
                Action::Ports => self.open_port_mapping(key),
                Action::Terminal => self.launch_remote_terminal(edition, &key.id, None, None, false),
                Action::Power(power_action) => {
                    if let Some(device) = self.detail_device(&key).cloned() {
                        self.begin_power(edition, device, power_action);
                    }
                }
            }
        }
    }
}

fn action_menu_item(ui: &mut egui::Ui, label: &str, detail: &str, issue: Option<&str>) -> bool {
    let response = crate::ui::controls::menu_row(ui, label, detail, None, issue.is_none(), false);
    // menu_row 禁用时采用 Sense::hover()，需用 on_hover_text 显示原因。
    let response = if let Some(reason) = issue {
        response.on_hover_text(reason)
    } else {
        response
    };
    if response.clicked() {
        ui.close();
        true
    } else {
        false
    }
}

fn row(
    ui: &mut egui::Ui,
    entry: &Entry,
    dual: bool,
    selected: bool,
    tags: Option<&[String]>,
    wallpapers: &mut crate::application::wallpaper::Wallpapers,
    popup_open_before: bool,
) -> Option<Action> {
    let device = &entry.device;
    let wide = ui.available_width() >= 760.0;
    let (rect, response) = ui.allocate_exact_size(
        vec2(ui.available_width(), if wide { 88.0 } else { 112.0 }),
        Sense::click(),
    );
    if !ui.is_rect_visible(rect) {
        return None;
    }
    let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::Button,
            true,
            format!("查看 {} 详情", display_alias(device)),
        )
    });
    let texture = wallpapers.texture(ui.ctx(), &entry.tag_key(), &device.wallpaper_url);
    let fill = if selected {
        crate::ui::theme::SELECTED
    } else if response.hovered() || response.contains_pointer() {
        crate::ui::theme::HOVER
    } else {
        SURFACE
    };
    let p = ui.painter();
    p.rect_filled(rect, theme::PANEL_RADIUS, fill);
    p.rect_stroke(
        rect,
        theme::PANEL_RADIUS,
        Stroke::new(
            1.0,
            if selected {
                crate::ui::theme::BORDER_FOCUS
            } else {
                LINE
            },
        ),
        egui::StrokeKind::Inside,
    );
    let preview = egui::Rect::from_min_size(rect.min + vec2(14.0, 12.0), vec2(116.0, 64.0));
    device_visuals::wallpaper(ui, preview, texture.as_ref(), device.platform);
    let icon =
        egui::Rect::from_min_size(preview.right_bottom() - vec2(29.0, 29.0), vec2(26.0, 26.0));
    ui.painter().rect_filled(icon, theme::CONTROL_RADIUS, BG);
    device_visuals::system_icon(ui.painter(), icon.shrink(3.0), device.platform);
    let actions_x = rect.right() - if entry.viewing { 168.0 } else { 92.0 };
    let status_x = if wide {
        actions_x - 120.0
    } else {
        rect.left() + 148.0
    };
    let metadata_x = if wide {
        status_x - 154.0
    } else {
        rect.left() + 260.0
    };
    let name_right = if wide {
        metadata_x - 16.0
    } else {
        actions_x - 12.0
    };
    let mut name = ui.new_child(egui::UiBuilder::new().max_rect(egui::Rect::from_min_max(
        rect.min + vec2(148.0, 18.0),
        egui::pos2(name_right, rect.top() + 70.0),
    )));
    name.add(
        egui::Label::new(
            RichText::new(display_alias(device))
                .size(crate::ui::theme::SECTION)
                .strong(),
        )
        .truncate(),
    );
    // 标签跟着 ID 一行显示，不额外占高度；太长的部分由 truncate 截掉。
    let mut id_line = format!(
        "{}{}",
        if entry.current { "本机 · " } else { "ID  " },
        device.device_id
    );
    for tag in tags.into_iter().flatten() {
        id_line.push_str("  #");
        id_line.push_str(tag);
    }
    if dual {
        let color = match entry.edition {
            Edition::Domestic => theme::ACCENT,
            Edition::International => theme::GREEN,
        };
        let galley = name.painter().layout_no_wrap(
            entry.edition.short_label().to_owned(),
            egui::FontId::proportional(crate::ui::theme::MICRO),
            color,
        );
        let badge_size = vec2(galley.size().x + 8.0, (galley.size().y + 3.0).max(15.0));
        name.scope(|ui| {
            // 覆盖默认 CONTROL_HEIGHT，避免水平行把 ID 行和迷你版本标签撑高。
            ui.spacing_mut().interact_size.y = badge_size.y;
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.horizontal(|ui| {
                let (badge_rect, _) = ui.allocate_exact_size(badge_size, Sense::hover());
                ui.painter()
                    .rect_filled(badge_rect, 3.0, color.gamma_multiply(0.16));
                let text_pos = badge_rect.center() - galley.size() * 0.5;
                ui.painter().galley(text_pos, galley, color);
                ui.add(
                    egui::Label::new(
                        RichText::new(id_line.clone())
                            .size(crate::ui::theme::TINY)
                            .color(MUTED),
                    )
                    .truncate()
                    .show_tooltip_when_elided(false),
                )
                .on_hover_text(id_line);
            });
        });
    } else {
        name.add(
            egui::Label::new(
                RichText::new(id_line.clone())
                    .size(crate::ui::theme::TINY)
                    .color(MUTED),
            )
            .truncate()
            .show_tooltip_when_elided(false),
        )
        .on_hover_text(id_line);
    }
    let status_rect = egui::Rect::from_min_size(
        egui::pos2(status_x, rect.top() + if wide { 30.0 } else { 77.0 }),
        crate::ui::theme::DEVICE_STATUS_SIZE.into(),
    );
    crate::ui::controls::device_status_badge(
        ui,
        status_rect,
        entry.status.label(),
        entry.status.color(),
    );
    let mut metadata = ui.new_child(egui::UiBuilder::new().max_rect(egui::Rect::from_min_max(
        egui::pos2(metadata_x, rect.top() + if wide { 22.0 } else { 82.0 }),
        egui::pos2(
            if wide {
                status_x - 12.0
            } else {
                rect.right() - 14.0
            },
            rect.bottom() - 8.0,
        ),
    )));
    if wide {
        metadata.label(RichText::new(device.platform_label()).size(crate::ui::theme::COMPACT_TEXT));
        metadata.add(
            egui::Label::new(
                RichText::new(if device.version_name.is_empty() {
                    "版本未知"
                } else {
                    &device.version_name
                })
                .size(crate::ui::theme::TINY)
                .color(MUTED),
            )
            .truncate(),
        );
    } else {
        metadata.add(
            egui::Label::new(
                RichText::new(format!(
                    "{} · {}",
                    device.platform_label(),
                    if device.version_name.is_empty() {
                        "版本未知"
                    } else {
                        &device.version_name
                    }
                ))
                .size(crate::ui::theme::TINY)
                .color(MUTED),
            )
            .truncate(),
        );
    }
    let mut action = None;
    let mut buttons = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(egui::Rect::from_min_max(
                egui::pos2(actions_x, rect.top() + 12.0),
                egui::pos2(
                    rect.right() - 14.0,
                    rect.top() + if wide { 76.0 } else { 70.0 },
                ),
            ))
            .layout(egui::Layout::right_to_left(Align::Center)),
    );
    if entry.viewing {
        let button = buttons.add_enabled(
            entry.connect_issue.is_none(),
            primary(if entry.own_session {
                "已打开"
            } else if entry.takeover {
                "接管"
            } else {
                "连接"
            }),
        );
        if button.clicked() {
            action = Some(Action::Connect);
        }
        if let Some(issue) = &entry.connect_issue {
            button.on_disabled_hover_text(issue);
        }
    }
    if entry.has_menu() {
        let menu_button = buttons.add(crate::ui::controls::secondary("操作"));
        egui::Popup::from_toggle_button_response(&menu_button)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .show(|ui| {
                ui.set_width(180.0);
                ui.spacing_mut().item_spacing.y = 2.0;
                // 菜单打开期间定期重绘，以便「传输中」「运行中」状态能及时刷新。
                ui.ctx().request_repaint_after(Duration::from_millis(500));
                let mut has_previous = false;
                if entry.viewing {
                    if action_menu_item(ui, "仅音频连接", "", entry.connect_issue.as_deref()) {
                        action = Some(Action::Audio);
                    }
                    if action_menu_item(
                        ui,
                        "应用窗口",
                        if entry.app_windows_active { "已连接" } else { "" },
                        entry.connect_issue.as_deref(),
                    ) {
                        action = Some(Action::AppWindows);
                    }
                    if entry.app_windows_active
                        && action_menu_item(ui, "断开应用窗口", "", None)
                    {
                        action = Some(Action::DisconnectAppWindows);
                    }
                    has_previous = true;
                }
                if entry.has_ports {
                    if has_previous {
                        ui.separator();
                    }
                    if action_menu_item(
                        ui,
                        "文件传输",
                        if entry.transferring { "传输中" } else { "" },
                        entry.transfer_issue,
                    ) {
                        action = Some(Action::Files);
                    }
                    #[cfg(target_os = "linux")]
                    if action_menu_item(ui, "FUSE 挂载", "", entry.transfer_issue) {
                        action = Some(Action::FuseMount);
                    }
                    if action_menu_item(
                        ui,
                        "端口转发",
                        if entry.port_running { "运行中" } else { "" },
                        entry.port_issue,
                    ) {
                        action = Some(Action::Ports);
                    }
                    if action_menu_item(ui, "新建终端", "", entry.terminal_issue) {
                        action = Some(Action::Terminal);
                    }
                    has_previous = true;
                }
                if !entry.power_items.is_empty() {
                    if has_previous {
                        ui.separator();
                    }
                    for (power_action, issue) in &entry.power_items {
                        if action_menu_item(ui, power_action.label(), "", issue.as_deref()) {
                            action = Some(Action::Power(*power_action));
                        }
                    }
                }
            });
    }
    // 刚点开或点掉别的弹窗时不把行点击当成进入详情页，避免误触。
    action.or_else(|| (!popup_open_before && response.clicked()).then_some(Action::Details))
}

fn compare_entries(a: &Entry, b: &Entry, sort: SortConfig) -> std::cmp::Ordering {
    compare_key(
        a.group,
        a.device.is_connected(),
        a.last_connected_at,
        display_alias(&a.device),
        a.edition,
        &a.device.device_id,
        b.group,
        b.device.is_connected(),
        b.last_connected_at,
        display_alias(&b.device),
        b.edition,
        &b.device.device_id,
        sort,
    )
}

#[allow(clippy::too_many_arguments)]
fn compare_key(
    a_group: usize,
    a_online: bool,
    a_last_connected: u64,
    a_alias: &str,
    a_edition: Edition,
    a_id: &str,
    b_group: usize,
    b_online: bool,
    b_last_connected: u64,
    b_alias: &str,
    b_edition: Edition,
    b_id: &str,
    sort: SortConfig,
) -> std::cmp::Ordering {
    a_group
        .cmp(&b_group)
        .then_with(|| {
            if sort.online_first {
                b_online.cmp(&a_online)
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .then_with(|| {
            if sort.sort == Sort::Recent {
                b_last_connected.cmp(&a_last_connected)
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .then_with(|| a_alias.to_lowercase().cmp(&b_alias.to_lowercase()))
        .then_with(|| a_edition.cmp(&b_edition))
        .then_with(|| a_id.cmp(b_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sorted_ids<'a>(items: &'a [(usize, bool, u64, &'a str, Edition, &'a str)], sort: SortConfig) -> Vec<&'a str> {
        let mut indices: Vec<usize> = (0..items.len()).collect();
        indices.sort_by(|&i, &j| {
            let a = items[i];
            let b = items[j];
            compare_key(
                a.0, a.1, a.2, a.3, a.4, a.5, b.0, b.1, b.2, b.3, b.4, b.5, sort,
            )
        });
        indices.into_iter().map(|i| items[i].5).collect()
    }

    #[test]
    fn sort_combinations_and_tie_breakers() {
        let items = [
            // (group, online, last_connected_at, alias, edition, id)
            (0, false, 300, "Alpha", Edition::Domestic, "a"),
            (0, true, 250, "Charlie", Edition::Domestic, "b"),
            (0, true, 100, "Bravo", Edition::Domestic, "c"),
            (0, false, 0, "Delta", Edition::Domestic, "d"),
            (1, true, 999, "AAA-Mobile", Edition::Domestic, "e"),
        ];

        // 名称 + 在线优先（默认）：在线按名称 Bravo(c), Charlie(b)，离线 Alpha(a), Delta(d)，最后组 1(e)
        assert_eq!(
            sorted_ids(
                &items,
                SortConfig {
                    sort: Sort::Name,
                    online_first: true,
                }
            ),
            vec!["c", "b", "a", "d", "e"]
        );

        // 名称 + 不区分在线：Alpha(a), Bravo(c), Charlie(b), Delta(d), 组 1(e)
        assert_eq!(
            sorted_ids(
                &items,
                SortConfig {
                    sort: Sort::Name,
                    online_first: false,
                }
            ),
            vec!["a", "c", "b", "d", "e"]
        );

        // 最近连接 + 在线优先：在线按时间 Charlie(b,250), Bravo(c,100)，离线 Alpha(a,300), Delta(d,0)，最后组 1(e)
        assert_eq!(
            sorted_ids(
                &items,
                SortConfig {
                    sort: Sort::Recent,
                    online_first: true,
                }
            ),
            vec!["b", "c", "a", "d", "e"]
        );

        // 最近连接 + 不区分在线：Alpha(a,300), Charlie(b,250), Bravo(c,100), Delta(d,0), 组 1(e)
        assert_eq!(
            sorted_ids(
                &items,
                SortConfig {
                    sort: Sort::Recent,
                    online_first: false,
                }
            ),
            vec!["a", "b", "c", "d", "e"]
        );
    }

    #[test]
    fn recent_sort_never_connected_falls_back_to_name() {
        let items = [
            (0, true, 0, "zeta", Edition::Domestic, "a"),
            (0, true, 0, "alpha", Edition::Domestic, "b"),
            (0, true, 50, "mid", Edition::Domestic, "c"),
        ];
        assert_eq!(
            sorted_ids(
                &items,
                SortConfig {
                    sort: Sort::Recent,
                    online_first: false,
                }
            ),
            vec!["c", "b", "a"]
        );
    }

    #[test]
    fn sort_config_round_trip_and_defaults() {
        let dir = std::env::temp_dir().join(format!(
            "openuuyc-sort-pref-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("device-list-preferences.json");

        assert_eq!(
            load_sort_configs_from(&path).unwrap(),
            [SortConfig::default(); 2]
        );
        assert!(SortConfig::default().online_first);
        assert_eq!(SortConfig::default().sort, Sort::Name);

        let saved = [
            SortConfig {
                sort: Sort::Recent,
                online_first: false,
            },
            SortConfig {
                sort: Sort::Name,
                online_first: true,
            },
        ];
        save_sort_configs_to(&path, saved).unwrap();
        assert_eq!(load_sort_configs_from(&path).unwrap(), saved);

        // 缺少字段时默认回退为 Name + online_first=true。
        std::fs::write(&path, br#"{"mine":{"sort":"recent"}}"#).unwrap();
        assert_eq!(
            load_sort_configs_from(&path).unwrap(),
            [
                SortConfig {
                    sort: Sort::Recent,
                    online_first: true,
                },
                SortConfig::default(),
            ]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
