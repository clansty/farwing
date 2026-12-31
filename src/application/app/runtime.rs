//! Device-center asynchronous worker and cancellation ownership.
mod guest;
use super::assist::AssistResult;
use super::messages::{DeviceMutation, GuiCommand, GuiEvent, MutationOutcome};
use super::phone::LoginMethod;
use super::{StartupStage, WORKER_TICK, assist, device_sync, power};
use crate::account::client::AuthenticatedClient;
use crate::account::edition::{Edition, EditionSettings};
use crate::account::login::{self, LoginProgress};
use crate::session::presence::{ActivePresence, PresenceEvent, PresenceState};
use anyhow::{Result, anyhow};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender};
use std::time::Instant;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

pub(super) struct GuiWorker {
    pub(super) commands: mpsc::UnboundedSender<GuiCommand>,
    pub(super) focus: watch::Sender<bool>,
    pub(super) events: Receiver<GuiEvent>,
    pub(super) thread: Option<std::thread::JoinHandle<()>>,
}

impl GuiWorker {
    pub(super) fn spawn(resume_resident: bool) -> Self {
        let (commands, command_receiver) = mpsc::unbounded_channel();
        let (focus, foreground) = watch::channel(false);
        let (event_sender, events) = std::sync::mpsc::channel();
        let self_commands = commands.clone();
        let thread = std::thread::spawn(move || {
            let runtime = match tokio::runtime::Runtime::new() {
                Ok(runtime) => runtime,
                Err(error) => {
                    let _ = event_sender
                        .send(GuiEvent::Error(format!("无法启动 GUI 后台服务：{error}")));
                    return;
                }
            };
            runtime.block_on(gui_worker_loop(
                command_receiver,
                self_commands,
                event_sender,
                foreground,
                resume_resident,
            ));
        });
        Self {
            commands,
            focus,
            events,
            thread: Some(thread),
        }
    }
}

impl Drop for GuiWorker {
    fn drop(&mut self) {
        let _ = self.commands.send(GuiCommand::Shutdown);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub(super) struct ActiveLogin {
    pub(super) generation: u64,
    pub(super) attempt: u64,
    pub(super) task: JoinHandle<Result<login::PreparedLogin>>,
    pub(super) progress: Receiver<LoginProgress>,
}

pub(super) struct ActiveSmsCode {
    pub(super) generation: u64,
    pub(super) attempt: u64,
    pub(super) phone: login::sms::PhoneNumber,
    pub(super) task: JoinHandle<login::sms::CodeOutcome>,
}

pub(super) struct ActiveEmailCode {
    pub(super) generation: u64,
    pub(super) attempt: u64,
    pub(super) email: login::email::EmailAddress,
    pub(super) task: JoinHandle<login::email::CodeOutcome>,
}

pub(super) async fn cancel_login_task(task: &mut Option<ActiveLogin>) {
    if let Some(login) = task.take() {
        login.task.abort();
        let _ = login.task.await;
    }
}

pub(super) async fn cancel_operation<T>(task: &mut Option<JoinHandle<T>>) {
    if let Some(task) = task.take() {
        task.abort();
        let _ = task.await;
    }
}

struct StartupMedia {
    generation: u64,
    cancel: tokio_util::sync::CancellationToken,
    task: JoinHandle<Result<()>>,
}

async fn cancel_startup_media(task: &mut Option<StartupMedia>) {
    if let Some(active) = task.take() {
        active.cancel.cancel();
        let _ = active.task.await;
    }
}

struct EditionWorker {
    edition: Edition,
    self_commands: mpsc::UnboundedSender<GuiCommand>,
    events: Sender<GuiEvent>,
    device_runtime: crate::session::device_session::DeviceRuntime,
    startup_last: Option<(u64, StartupStage)>,
    startup_media: Option<StartupMedia>,
    media_ready: Option<u64>,
    client: Option<Arc<AuthenticatedClient>>,
    allow_load: bool,
    device_sync: device_sync::DeviceSync,
    presence_online: bool,
    mutation_is_power: bool,
    login_task: Option<ActiveLogin>,
    sms_login_task: Option<ActiveLogin>,
    email_login_task: Option<ActiveLogin>,
    google_login_task: Option<ActiveLogin>,
    commit_gate: login::LoginCommitGate,
    sms_task: Option<ActiveSmsCode>,
    sms_gate: login::sms::SmsGate,
    email_task: Option<ActiveEmailCode>,
    email_gate: login::email::EmailGate,
    catalog_generation: u64,
    mutation_task: Option<JoinHandle<Result<MutationOutcome>>>,
    mutation_generation: u64,
    logout_task: Option<JoinHandle<crate::account::client::LogoutOutcome>>,
    assist_lists_task: Option<JoinHandle<(u64, Result<crate::account::assist::SavedLists>)>>,
    assist_operation_task: Option<JoinHandle<(u64, u64, Result<AssistResult>)>>,
    assist_operation_is_query: bool,
    assist_operation_context: (u64, u64),
    assist_lists_generation: u64,
    next_assist_refresh: Option<Instant>,
    host_signal: Option<ActivePresence>,
    presence_stopped: bool,
    guest: guest::Guest,
    guest_allowed: bool,
}

impl EditionWorker {
    fn start(
        edition: Edition,
        self_commands: mpsc::UnboundedSender<GuiCommand>,
        events: Sender<GuiEvent>,
    ) -> Option<Self> {
        let device_runtime = match crate::session::device_session::DeviceRuntime::start(edition) {
            Ok(runtime) => runtime,
            Err(error) => {
                let _ = events.send(GuiEvent::SessionUnavailable(
                    edition,
                    format!("无法打开{}设备身份：{error:#}", edition.label()),
                ));
                return None;
            }
        };
        let _ = events.send(GuiEvent::Startup(edition, 0, StartupStage::Credentials));
        Some(Self {
            edition,
            self_commands,
            events,
            device_runtime,
            startup_last: None,
            startup_media: None,
            media_ready: None,
            client: None,
            allow_load: true,
            device_sync: device_sync::DeviceSync::for_edition(edition),
            presence_online: false,
            mutation_is_power: false,
            login_task: None,
            sms_login_task: None,
            email_login_task: None,
            google_login_task: None,
            commit_gate: login::LoginCommitGate::default(),
            sms_task: None,
            sms_gate: login::sms::SmsGate::default(),
            email_task: None,
            email_gate: login::email::EmailGate::default(),
            catalog_generation: 0,
            mutation_task: None,
            mutation_generation: 0,
            logout_task: None,
            assist_lists_task: None,
            assist_operation_task: None,
            assist_operation_is_query: false,
            assist_operation_context: (0, 0),
            assist_lists_generation: 0,
            next_assist_refresh: Some(Instant::now()),
            host_signal: None,
            presence_stopped: false,
            guest: guest::Guest::default(),
            guest_allowed: false,
        })
    }

    async fn cancel_all_auth_tasks(&mut self) {
        if let Some(active) = self.sms_task.take() {
            active.task.abort();
            let _ = active.task.await;
        }
        if let Some(active) = self.email_task.take() {
            active.task.abort();
            let _ = active.task.await;
        }
        self.sms_gate.cancel();
        self.email_gate.cancel();
        cancel_login_task(&mut self.login_task).await;
        cancel_login_task(&mut self.sms_login_task).await;
        cancel_login_task(&mut self.email_login_task).await;
        cancel_login_task(&mut self.google_login_task).await;
        self.commit_gate = login::LoginCommitGate::default();
    }

    async fn stop_resident_mode_change(&mut self) {
        stop_active_signal(&mut self.host_signal).await;
        self.guest.close().await;
        self.presence_stopped = false;
    }

    fn touch_ui(&self) {
        if let Some(host) = self
            .client
            .as_ref()
            .filter(|c| c.is_active())
            .map(|c| &c.host)
            .or_else(|| self.guest.client.as_ref().map(|c| &c.host))
        {
            host.assistance.touch_ui();
        }
    }

    async fn handle_command(&mut self, command: GuiCommand) {
        let edition = self.edition;
        match command {
            GuiCommand::UpdateMcpSettings(_) => {}
            GuiCommand::HostAssist {
                generation, action, ..
            } => {
                if generation == self.catalog_generation
                    && self.logout_task.is_none()
                    && let Some(current) = self
                        .client
                        .as_ref()
                        .map(|c| crate::session::host_client::HostClient::from(c.clone()))
                        .or_else(|| self.guest.client.clone())
                {
                    let result = if crate::platform::host_service::resident::managed() {
                        crate::platform::host_service::resident::request(
                            crate::platform::host_service::resident::Request::Assist {
                                edition,
                                account: current.generation(),
                                action,
                            },
                        )
                        .await
                        .map(|_| ())
                    } else {
                        current.host.assistance.act(action)
                    };
                    if let Err(error) = result {
                        let _ = self.events.send(GuiEvent::HostAssistFailed {
                            edition,
                            generation,
                            error: error.to_string(),
                        });
                    }
                }
            }
            GuiCommand::RefreshHostAudioDevices { generation, .. } => {
                if generation == self.catalog_generation
                    && self.logout_task.is_none()
                    && let Some(client) = self.client.as_ref().filter(|c| c.is_active())
                {
                    client.host.refresh_audio_devices().await;
                }
            }
            GuiCommand::SaveHostSettings { generation, .. } => {
                if generation == self.catalog_generation
                    && self.logout_task.is_none()
                    && let Some(host) = self
                        .client
                        .as_ref()
                        .filter(|c| c.is_active())
                        .map(|c| c.host.clone())
                        .or_else(|| self.guest.client.as_ref().map(|c| c.host.clone()))
                {
                    host.persist_settings().await;
                    crate::platform::host_service::settings_saved();
                }
            }
            GuiCommand::View {
                generation,
                key,
                alias,
                device_id,
                assist,
                options,
                viewer_window_mode,
                background,
                takeover,
                ..
            } => {
                let result = if generation == self.catalog_generation && self.logout_task.is_none()
                {
                    self.client
                        .as_ref()
                        .map(|client| {
                            crate::session::controller::windows::start(
                                Arc::clone(client),
                                alias.clone(),
                                device_id.clone(),
                                assist,
                                options,
                                viewer_window_mode,
                                background,
                                takeover,
                            )
                        })
                        .ok_or_else(|| "请先登录".to_owned())
                } else {
                    Err("账号状态已改变".into())
                };
                let _ = self.events.send(GuiEvent::Viewer(
                    edition, generation, key, alias, device_id, result,
                ));
            }
            GuiCommand::Ports {
                generation,
                device,
                options,
                ..
            } => {
                if generation == self.catalog_generation
                    && self.logout_task.is_none()
                    && let Some(client) = &self.client
                {
                    if let Err(error) = crate::features::port_mapping::ui::open(
                        Arc::clone(client),
                        device,
                        options,
                    ) {
                        let _ = self.events.send(GuiEvent::Error(error.to_string()));
                    }
                }
            }
            GuiCommand::Files {
                generation,
                device,
                options,
                ..
            } => {
                if generation == self.catalog_generation
                    && self.logout_task.is_none()
                    && let Some(client) = &self.client
                {
                    if let Err(error) = crate::features::file_transfer::ui::open(
                        Arc::clone(client),
                        device,
                        options,
                    ) {
                        let _ = self.events.send(GuiEvent::Error(error.to_string()));
                    }
                }
            }
            #[cfg(target_os = "linux")]
            GuiCommand::FuseMount {
                generation,
                device,
                options,
                ..
            } => {
                let events = self.events.clone();
                let allowed = generation == self.catalog_generation && self.logout_task.is_none();
                let client = allowed
                    .then(|| self.client.as_ref().map(Arc::clone))
                    .flatten();
                match client {
                    Some(client) => {
                        tokio::task::spawn_blocking(move || {
                            let result = crate::features::file_transfer::fuse::mount(
                                client, device, options,
                            )
                            .map_err(|error| format!("{error:#}"));
                            let _ = events.send(GuiEvent::FuseMounted(edition, generation, result));
                        });
                    }
                    None => {
                        let _ = events.send(GuiEvent::FuseMounted(
                            edition,
                            generation,
                            Err("设备后台服务已停止或已切换账号，请重试".to_owned()),
                        ));
                    }
                }
            }
            #[cfg(target_os = "linux")]
            GuiCommand::FuseUnmount { generation, .. } => {
                let events = self.events.clone();
                tokio::task::spawn_blocking(move || {
                    let result = crate::features::file_transfer::fuse::unmount()
                        .map_err(|error| format!("{error:#}"));
                    let _ = events.send(GuiEvent::FuseUnmounted(edition, generation, result));
                });
            }
            GuiCommand::Diagnostics {
                generation,
                device,
                options,
                ..
            } => {
                if generation == self.catalog_generation
                    && self.logout_task.is_none()
                    && let Some(client) = &self.client
                {
                    crate::diagnostics::remote::service::start(Arc::clone(client), device, options);
                }
            }
            GuiCommand::Terminal {
                generation, device, ..
            } => {
                if generation == self.catalog_generation
                    && self.logout_task.is_none()
                    && let Some(client) = &self.client
                {
                    crate::features::terminal::relay::ensure(Arc::clone(client));
                    crate::features::terminal::service::start(Arc::clone(client), device);
                }
            }
            GuiCommand::TerminalStopped { done, .. } => {
                let refresh_commands = self.self_commands.clone();
                tokio::spawn(async move {
                    let _ =
                        tokio::time::timeout(std::time::Duration::from_secs(5), done.cancelled())
                            .await;
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                    let _ = refresh_commands.send(GuiCommand::Refresh(Some(edition)));
                });
            }
            GuiCommand::AppWindows {
                generation,
                device,
                options,
                takeover,
                ..
            } => {
                if generation == self.catalog_generation
                    && self.logout_task.is_none()
                    && let Some(client) = &self.client
                {
                    crate::features::window_atlas::service::start(
                        Arc::clone(client),
                        device,
                        options,
                        takeover,
                    );
                }
            }
            GuiCommand::RefreshAssist(_) => {
                if self.assist_lists_task.is_none() {
                    self.next_assist_refresh = Some(Instant::now());
                }
            }
            GuiCommand::CancelAssistCheck(_) => {
                if self.assist_operation_is_query {
                    cancel_operation(&mut self.assist_operation_task).await;
                }
            }
            GuiCommand::AssistOperation {
                generation,
                sequence,
                operation,
                ..
            } => {
                if generation != self.catalog_generation
                    || self.logout_task.is_some()
                    || self.assist_operation_task.is_some()
                    || self.client.is_none()
                {
                    let _ = self.events.send(GuiEvent::AssistOperation(
                        edition,
                        generation,
                        sequence,
                        Err("当前无法处理远程协助操作".into()),
                    ));
                } else if let Some(client) = &self.client {
                    let client = Arc::clone(client);
                    self.assist_operation_is_query = operation.is_query();
                    if !self.assist_operation_is_query {
                        cancel_operation(&mut self.assist_lists_task).await;
                    }
                    self.assist_operation_context = (generation, sequence);
                    self.assist_operation_task = Some(tokio::spawn(async move {
                        (
                            generation,
                            sequence,
                            assist::execute(client, operation).await,
                        )
                    }));
                }
            }
            GuiCommand::RequestSms {
                generation,
                attempt,
                phone,
                agreed,
            } => {
                if generation != self.catalog_generation
                    || self.logout_task.is_some()
                    || self.sms_login_task.is_some()
                    || self.sms_task.is_some()
                {
                    let _ = self
                        .events
                        .send(GuiEvent::SmsCooldown(self.sms_gate.resend_at()));
                    let _ = self.events.send(GuiEvent::SmsCodeFinished {
                        generation,
                        attempt,
                        phone,
                        dispatched: false,
                        result: Err("请等待当前操作完成".into()),
                    });
                    return;
                }
                let deadline = match self.sms_gate.begin_request(Instant::now(), agreed) {
                    Ok(deadline) => deadline,
                    Err(error) => {
                        let _ = self
                            .events
                            .send(GuiEvent::SmsCooldown(self.sms_gate.resend_at()));
                        let _ = self.events.send(GuiEvent::SmsCodeFinished {
                            generation,
                            attempt,
                            phone,
                            dispatched: false,
                            result: Err(error.to_string()),
                        });
                        return;
                    }
                };
                self.catalog_generation = generation;
                self.device_sync.reset().await;
                self.presence_online = false;
                stop_active_signal(&mut self.host_signal).await;
                self.client = None;
                self.allow_load = false;
                let _ = self.events.send(GuiEvent::SmsCooldown(Some(deadline)));
                self.sms_task = Some(ActiveSmsCode {
                    generation,
                    attempt,
                    phone: phone.clone(),
                    task: tokio::spawn(login::sms::request_code(
                        self.device_runtime.handle(),
                        phone,
                    )),
                });
            }
            GuiCommand::LoginSms {
                generation,
                attempt,
                phone,
                code,
                agreed,
            } => {
                let ready = if generation != self.catalog_generation
                    || self.logout_task.is_some()
                    || self.sms_login_task.is_some()
                    || self.sms_task.is_some()
                {
                    Err(anyhow!("登录操作已改变，请重新获取验证码"))
                } else {
                    self.sms_gate.validate_submission(&phone, &code, agreed)
                };
                if let Err(error) = ready {
                    let _ = self.events.send(GuiEvent::LoginFinished(
                        edition,
                        LoginMethod::Phone,
                        generation,
                        attempt,
                        Err(error),
                    ));
                    return;
                }
                let device = self.device_runtime.handle();
                let (progress, receiver) = std::sync::mpsc::channel();
                let gate = self.commit_gate.clone();
                self.sms_login_task = Some(ActiveLogin {
                    generation,
                    attempt,
                    progress: receiver,
                    task: tokio::spawn(async move {
                        let result = login::sms::prepare_login(
                            device,
                            gate,
                            phone.clone(),
                            code.clone(),
                            move |event| {
                                let _ = progress.send(event);
                            },
                        )
                        .await;
                        result.map_err(|error| {
                            anyhow!(login::sms::error_message(&error, Some(&phone), Some(&code)))
                        })
                    }),
                });
            }
            GuiCommand::RequestEmailCode {
                generation,
                attempt,
                email,
                agreed,
            } => {
                if generation != self.catalog_generation
                    || self.logout_task.is_some()
                    || self.email_login_task.is_some()
                    || self.email_task.is_some()
                {
                    let _ = self
                        .events
                        .send(GuiEvent::EmailCooldown(self.email_gate.resend_at()));
                    let _ = self.events.send(GuiEvent::EmailCodeFinished {
                        generation,
                        attempt,
                        email,
                        dispatched: false,
                        result: Err("请等待当前操作完成".into()),
                    });
                    return;
                }
                let deadline = match self.email_gate.begin_request(Instant::now(), agreed) {
                    Ok(deadline) => deadline,
                    Err(error) => {
                        let _ = self
                            .events
                            .send(GuiEvent::EmailCooldown(self.email_gate.resend_at()));
                        let _ = self.events.send(GuiEvent::EmailCodeFinished {
                            generation,
                            attempt,
                            email,
                            dispatched: false,
                            result: Err(error.to_string()),
                        });
                        return;
                    }
                };
                self.catalog_generation = generation;
                self.device_sync.reset().await;
                self.presence_online = false;
                stop_active_signal(&mut self.host_signal).await;
                self.client = None;
                self.allow_load = false;
                let _ = self.events.send(GuiEvent::EmailCooldown(Some(deadline)));
                self.email_task = Some(ActiveEmailCode {
                    generation,
                    attempt,
                    email: email.clone(),
                    task: tokio::spawn(login::email::request_code(
                        self.device_runtime.handle(),
                        email,
                    )),
                });
            }
            GuiCommand::LoginEmail {
                generation,
                attempt,
                email,
                code,
                agreed,
            } => {
                let ready = if generation != self.catalog_generation
                    || self.logout_task.is_some()
                    || self.email_login_task.is_some()
                    || self.email_task.is_some()
                {
                    Err(anyhow!("登录操作已改变，请重新获取验证码"))
                } else {
                    self.email_gate.validate_submission(&email, &code, agreed)
                };
                if let Err(error) = ready {
                    let _ = self.events.send(GuiEvent::LoginFinished(
                        edition,
                        LoginMethod::Email,
                        generation,
                        attempt,
                        Err(error),
                    ));
                    return;
                }
                let device = self.device_runtime.handle();
                let (progress, receiver) = std::sync::mpsc::channel();
                let gate = self.commit_gate.clone();
                self.email_login_task = Some(ActiveLogin {
                    generation,
                    attempt,
                    progress: receiver,
                    task: tokio::spawn(async move {
                        let result = login::email::prepare_login(
                            device,
                            gate,
                            email.clone(),
                            code.clone(),
                            move |event| {
                                let _ = progress.send(event);
                            },
                        )
                        .await;
                        result.map_err(|error| {
                            anyhow!(login::email::error_message(
                                &error,
                                Some(&email),
                                Some(&code)
                            ))
                        })
                    }),
                });
            }
            GuiCommand::StartGoogleLogin {
                generation,
                attempt,
            } => {
                if self.logout_task.is_some() || generation != self.catalog_generation {
                    return;
                }
                cancel_operation(&mut self.assist_lists_task).await;
                cancel_operation(&mut self.assist_operation_task).await;
                self.catalog_generation = generation;
                cancel_login_task(&mut self.google_login_task).await;
                self.device_sync.reset().await;
                self.presence_online = false;
                stop_active_signal(&mut self.host_signal).await;
                self.client = None;
                self.allow_load = false;
                let (progress, receiver) = std::sync::mpsc::channel();
                self.google_login_task = Some(ActiveLogin {
                    generation,
                    attempt,
                    progress: receiver,
                    task: tokio::spawn(login::google::prepare_login_with_gate(
                        self.device_runtime.handle(),
                        self.commit_gate.clone(),
                        move |event| {
                            let _ = progress.send(event);
                        },
                    )),
                });
            }
            GuiCommand::Detail(key) => {
                self.device_sync.detail(key.id);
            }
            GuiCommand::Mutate {
                generation, change, ..
            } => {
                if generation != self.catalog_generation
                    || self.mutation_task.is_some()
                    || self.logout_task.is_some()
                    || self.client.is_none()
                {
                    let _ = self.events.send(GuiEvent::MutationFinished(
                        edition,
                        generation,
                        Err("当前无法执行设备操作，未发送请求".into()),
                    ));
                } else if let Some(client) = &self.client {
                    let client = Arc::clone(client);
                    self.mutation_generation = generation;
                    self.mutation_is_power = matches!(&change, DeviceMutation::Power { .. });
                    let report = self.events.clone();
                    self.mutation_task = Some(tokio::spawn(async move {
                        match change {
                            DeviceMutation::Rename { id, alias, .. } => {
                                let (actual, message) =
                                    client.rename_owned_device(&id, &alias).await?;
                                Ok(MutationOutcome::Changed {
                                    message,
                                    change: crate::account::device_change::DeviceChange::renamed(
                                        id, actual,
                                    ),
                                })
                            }
                            DeviceMutation::Remove { id, .. } => {
                                let message = client.remove_account_device(&id).await?;
                                Ok(MutationOutcome::Changed {
                                    message,
                                    change: crate::account::device_change::DeviceChange::removed(
                                        id,
                                    ),
                                })
                            }
                            DeviceMutation::Power { device, action, .. } => {
                                let receipt = client
                                    .power_owned_device(&device, action, || {
                                        let _ = report.send(GuiEvent::PowerDispatched(
                                            edition,
                                            generation,
                                            device.device_id.clone(),
                                            action,
                                        ));
                                    })
                                    .await?;
                                Ok(MutationOutcome::Power(Box::new(power::AcceptedPower {
                                    device,
                                    action,
                                    receipt,
                                })))
                            }
                        }
                    }));
                }
            }
            GuiCommand::Refresh(_) => {
                self.device_sync.manual_refresh();
                self.allow_load = true;
            }
            GuiCommand::Login {
                generation,
                attempt,
                ..
            } if self.logout_task.is_none() && generation == self.catalog_generation => {
                cancel_operation(&mut self.assist_lists_task).await;
                cancel_operation(&mut self.assist_operation_task).await;
                self.catalog_generation = generation;
                cancel_login_task(&mut self.login_task).await;
                self.device_sync.reset().await;
                self.presence_online = false;
                stop_active_signal(&mut self.host_signal).await;
                self.client = None;
                self.allow_load = false;
                let (progress, receiver) = std::sync::mpsc::channel();
                self.login_task = Some(ActiveLogin {
                    generation,
                    attempt,
                    progress: receiver,
                    task: tokio::spawn(login::prepare_login_with_gate(
                        self.device_runtime.handle(),
                        self.commit_gate.clone(),
                        move |event| {
                            let _ = progress.send(event);
                        },
                    )),
                });
            }
            GuiCommand::Login { .. } => {}
            GuiCommand::CancelQr(_, generation) => {
                if generation == self.catalog_generation {
                    cancel_login_task(&mut self.login_task).await;
                }
            }
            GuiCommand::CancelSms(generation) => {
                if generation == self.catalog_generation {
                    if let Some(active) = self.sms_task.take() {
                        active.task.abort();
                        let _ = active.task.await;
                    }
                    cancel_login_task(&mut self.sms_login_task).await;
                    self.sms_gate.cancel();
                }
            }
            GuiCommand::CancelEmail(generation) => {
                if generation == self.catalog_generation {
                    if let Some(active) = self.email_task.take() {
                        active.task.abort();
                        let _ = active.task.await;
                    }
                    cancel_login_task(&mut self.email_login_task).await;
                    self.email_gate.cancel();
                }
            }
            GuiCommand::CancelGoogleLogin(generation) => {
                if generation == self.catalog_generation {
                    cancel_login_task(&mut self.google_login_task).await;
                }
            }
            GuiCommand::CancelLogin(_, generation) => {
                self.cancel_all_auth_tasks().await;
                self.catalog_generation = generation;
            }
            GuiCommand::Logout(_) if self.logout_task.is_none() => {
                cancel_operation(&mut self.assist_lists_task).await;
                cancel_operation(&mut self.assist_operation_task).await;
                self.cancel_all_auth_tasks().await;
                self.device_sync.reset().await;
                self.presence_online = false;
                self.allow_load = false;
                crate::account::reporting::clear(edition);
                crate::session::controller::windows::shutdown_edition(edition).await;
                if let Some(client) = self.client.take() {
                    self.logout_task = Some(tokio::spawn(async move { client.logout().await }));
                } else {
                    let _ = self.events.send(GuiEvent::LoggedOut(
                        edition,
                        crate::account::client::LogoutOutcome {
                            remote_error: Some("没有可用账号会话，未发送服务端退出请求".into()),
                            local_error: None,
                        },
                    ));
                }
                stop_active_signal(&mut self.host_signal).await;
            }
            GuiCommand::Logout(_)
            | GuiCommand::SelectInitialEdition(_)
            | GuiCommand::SetEditions(_)
            | GuiCommand::PrepareExit
            | GuiCommand::Shutdown => {}
        }
    }

    async fn tick(&mut self, refresh_active: bool) {
        let edition = self.edition;
        if self.sms_task.as_ref().is_some_and(|s| s.task.is_finished()) {
            let active = self.sms_task.take().expect("finished SMS request");
            let outcome = active
                .task
                .await
                .unwrap_or_else(|error| login::sms::CodeOutcome {
                    dispatched: false,
                    result: Err(error.into()),
                });
            if active.generation == self.catalog_generation {
                if outcome.dispatched {
                    self.sms_gate.dispatched(active.phone.clone());
                }
                let result = outcome
                    .result
                    .map_err(|error| login::sms::error_message(&error, Some(&active.phone), None));
                let _ = self.events.send(GuiEvent::SmsCodeFinished {
                    generation: active.generation,
                    attempt: active.attempt,
                    phone: active.phone,
                    dispatched: outcome.dispatched,
                    result,
                });
            }
        }

        if self
            .email_task
            .as_ref()
            .is_some_and(|s| s.task.is_finished())
        {
            let active = self.email_task.take().expect("finished email request");
            let outcome = active
                .task
                .await
                .unwrap_or_else(|error| login::email::CodeOutcome {
                    dispatched: false,
                    result: Err(error.into()),
                });
            if active.generation == self.catalog_generation {
                if outcome.dispatched {
                    self.email_gate.dispatched(active.email.clone());
                }
                let result = outcome.result.map_err(|error| {
                    login::email::error_message(&error, Some(&active.email), None)
                });
                let _ = self.events.send(GuiEvent::EmailCodeFinished {
                    generation: active.generation,
                    attempt: active.attempt,
                    email: active.email,
                    dispatched: outcome.dispatched,
                    result,
                });
            }
        }

        let methods = match edition {
            Edition::Domestic => [LoginMethod::Qr, LoginMethod::Phone].as_slice(),
            Edition::International => [LoginMethod::Google, LoginMethod::Email].as_slice(),
        };
        for &method in methods {
            let task = match method {
                LoginMethod::Qr => &mut self.login_task,
                LoginMethod::Phone => &mut self.sms_login_task,
                LoginMethod::Email => &mut self.email_login_task,
                LoginMethod::Google => &mut self.google_login_task,
            };
            if let Some(login) = task.as_ref() {
                while let Ok(progress) = login.progress.try_recv() {
                    let _ = self.events.send(GuiEvent::LoginProgress(
                        edition,
                        method,
                        login.generation,
                        login.attempt,
                        progress,
                    ));
                }
            }
            if !task.as_ref().is_some_and(|login| login.task.is_finished()) {
                continue;
            }
            let login = task.take().expect("finished login");
            if login.generation != self.catalog_generation {
                login.task.abort();
                let _ = login.task.await;
                continue;
            }
            let result = match login.task.await {
                Ok(Ok(prepared)) => {
                    self.guest.close().await;
                    prepared.commit().map(|_| ())
                }
                Ok(Err(error)) => Err(error),
                Err(error) => Err(error.into()),
            };
            if result.is_ok() {
                self.guest_allowed = false;
                self.cancel_all_auth_tasks().await;
                self.catalog_generation = self.catalog_generation.wrapping_add(1);
                self.allow_load = true;
                self.device_sync.refresh(false);
            }
            let _ = self.events.send(GuiEvent::LoginFinished(
                edition,
                method,
                login.generation,
                login.attempt,
                result,
            ));
        }

        if self
            .assist_operation_task
            .as_ref()
            .is_some_and(JoinHandle::is_finished)
        {
            let query = self.assist_operation_is_query;
            match self
                .assist_operation_task
                .take()
                .expect("finished assist operation")
                .await
            {
                Ok((generation, sequence, result)) => {
                    if !query {
                        cancel_operation(&mut self.assist_lists_task).await;
                        self.next_assist_refresh = Some(Instant::now());
                    }
                    let _ = self.events.send(GuiEvent::AssistOperation(
                        edition,
                        generation,
                        sequence,
                        result.map_err(assist::operation_error),
                    ));
                }
                Err(error) => {
                    let _ = self.events.send(GuiEvent::AssistOperation(
                        edition,
                        self.assist_operation_context.0,
                        self.assist_operation_context.1,
                        Err(format!("远程协助操作中断：{error}")),
                    ));
                }
            }
        }
        if self
            .assist_lists_task
            .as_ref()
            .is_some_and(JoinHandle::is_finished)
        {
            match self
                .assist_lists_task
                .take()
                .expect("finished assist list")
                .await
            {
                Ok((generation, result)) => {
                    let _ = self.events.send(GuiEvent::AssistLists(
                        edition,
                        generation,
                        result.map_err(assist::operation_error),
                    ));
                }
                Err(error) => {
                    let _ = self.events.send(GuiEvent::AssistLists(
                        edition,
                        self.assist_lists_generation,
                        Err(format!("记录读取中断：{error}")),
                    ));
                }
            }
        }
        if self
            .logout_task
            .as_ref()
            .is_some_and(JoinHandle::is_finished)
        {
            let result = self.logout_task.take().expect("finished logout").await;
            match result {
                Ok(outcome) => {
                    self.guest_allowed = outcome.local_error.is_none();
                    let _ = self.events.send(GuiEvent::LoggedOut(edition, outcome));
                }
                Err(error) => {
                    let _ = self.events.send(GuiEvent::LoggedOut(
                        edition,
                        crate::account::client::LogoutOutcome {
                            remote_error: Some(format!("退出后台任务异常：{error}")),
                            local_error: Some("后台退出未完成，凭据删除结果未知".into()),
                        },
                    ));
                }
            }
        }

        if let Some(signal) = &self.host_signal {
            while let Ok(event) = signal.events.try_recv() {
                match event {
                    PresenceEvent::State(state) => {
                        let online = matches!(state, PresenceState::Online);
                        if online && !self.presence_online {
                            self.device_sync.resynchronize();
                            self.next_assist_refresh = Some(Instant::now());
                        }
                        self.presence_online = online;
                        let _ = self.events.send(GuiEvent::Presence(edition, state));
                    }
                    PresenceEvent::Warning(message) => {
                        let _ = self.events.send(GuiEvent::Warning(message));
                    }
                    PresenceEvent::DeviceChanged(change) => {
                        let name = self
                            .client
                            .as_ref()
                            .map(|c| c.account_name())
                            .unwrap_or_default();
                        self.device_sync.change(
                            change,
                            &self.events,
                            self.catalog_generation,
                            &name,
                        );
                    }
                    PresenceEvent::DevicesResync => self.device_sync.resynchronize(),
                }
            }
        }
        if self.client.as_ref().is_some_and(|client| !client.is_active()) {
            cancel_operation(&mut self.assist_lists_task).await;
            cancel_operation(&mut self.assist_operation_task).await;
            self.cancel_all_auth_tasks().await;
            cancel_operation(&mut self.mutation_task).await;

            self.device_sync.reset().await;
            self.presence_online = false;
            self.client = None;
            self.allow_load = false;
            crate::account::reporting::clear(edition);
            let _ = self.events.send(GuiEvent::AccountEnded(
                edition,
                format!(
                    "{}账号会话已结束，正在关闭对应观看连接；请重新登录",
                    edition.label()
                ),
            ));
            stop_active_signal(&mut self.host_signal).await;
        }

        if self
            .mutation_task
            .as_ref()
            .is_some_and(JoinHandle::is_finished)
        {
            let result = self
                .mutation_task
                .take()
                .expect("finished mutation")
                .await
                .unwrap_or_else(|e| Err(e.into()))
                .map_err(|e| format!("{e:#}"));
            if let Ok(MutationOutcome::Changed { change, .. }) = &result {
                let name = self
                    .client
                    .as_ref()
                    .map(|c| c.account_name())
                    .unwrap_or_default();
                self.device_sync.change(
                    change.clone(),
                    &self.events,
                    self.catalog_generation,
                    &name,
                );
            } else if result.is_err() && self.mutation_is_power {
                self.device_sync.refresh_status();
            }
            let _ = self.events.send(GuiEvent::MutationFinished(
                edition,
                self.mutation_generation,
                result,
            ));
        }

        if let Some(signal) = self.host_signal.as_ref()
            && signal.task.is_finished()
        {
            let signal = self.host_signal.take().expect("finished presence");
            self.presence_stopped = true;
            if let Err(error) = signal.task.await.unwrap_or_else(|error| Err(error.into())) {
                let _ = self.events.send(GuiEvent::Warning(format!(
                    "{}在线会话已停止：{error:#}",
                    edition.label()
                )));
            }
            let _ = self
                .events
                .send(GuiEvent::Presence(edition, PresenceState::Offline));
        }

        if self.client.is_none()
            || self.logout_task.is_some()
            || self
                .startup_media
                .as_ref()
                .is_some_and(|task| task.generation != self.catalog_generation)
        {
            cancel_startup_media(&mut self.startup_media).await;
            self.media_ready = None;
        }
        let any_login_active = self.login_task.is_some()
            || self.sms_login_task.is_some()
            || self.sms_task.is_some()
            || self.email_login_task.is_some()
            || self.email_task.is_some()
            || self.google_login_task.is_some();
        if self.client.is_none() && self.allow_load && !any_login_active && self.logout_task.is_none()
        {
            let _ = self.events.send(GuiEvent::Startup(
                edition,
                self.catalog_generation,
                StartupStage::Credentials,
            ));
            match AuthenticatedClient::from_saved_session_with_device(self.device_runtime.handle())
            {
                Ok(loaded) => {
                    self.client = Some(Arc::new(loaded));
                    self.presence_stopped = false;
                }
                Err(error) => {
                    self.allow_load = false;
                    let event = if error
                        .downcast_ref::<crate::account::client::NoSavedSession>()
                        .is_some()
                    {
                        self.guest_allowed = true;
                        GuiEvent::SignedOut(edition)
                    } else {
                        tracing::warn!(?edition, %error, "saved account could not be opened; credentials retained");
                        GuiEvent::SessionUnavailable(
                            edition,
                            format!("无法打开{}账号会话：{error:#}", edition.label()),
                        )
                    };
                    let _ = self.events.send(event);
                }
            }
        }
        if self.client.is_none() && self.guest_allowed && self.logout_task.is_none() {
            self.guest
                .poll(
                    edition,
                    self.device_runtime.handle(),
                    self.catalog_generation,
                    &self.events,
                )
                .await;
        } else if self.guest.client.is_some() {
            self.guest.close().await;
        }
        if let Some(active_client) = &self.client {
            if self.logout_task.is_some() {
                return;
            }
            crate::features::terminal::relay::ensure(Arc::clone(active_client));
            if self.media_ready != Some(self.catalog_generation) {
                if self.startup_media.is_none() {
                    let host = active_client.host.clone();
                    let cancel = tokio_util::sync::CancellationToken::new();
                    let task_cancel = cancel.clone();
                    self.startup_media = Some(StartupMedia {
                        generation: self.catalog_generation,
                        cancel,
                        task: tokio::spawn(async move { host.prepare_startup(task_cancel).await }),
                    });
                    self.startup_last = Some((self.catalog_generation, StartupStage::Media));
                    let _ = self.events.send(GuiEvent::Startup(
                        edition,
                        self.catalog_generation,
                        StartupStage::Media,
                    ));
                }
                if !self
                    .startup_media
                    .as_ref()
                    .is_some_and(|task| task.task.is_finished())
                {
                    return;
                }
                let prepared = self
                    .startup_media
                    .take()
                    .expect("completed media preparation");
                if let Err(error) = prepared
                    .task
                    .await
                    .unwrap_or_else(|error| Err(error.into()))
                {
                    let _ = self.events.send(GuiEvent::Warning(format!(
                        "本机媒体能力检查失败：{error:#}；连接时将重新检查"
                    )));
                }
                self.media_ready = Some(self.catalog_generation);
            }
            let stage = match active_client.restoration_stage() {
                crate::account::client::RestorationStage::Device => StartupStage::Device,
                crate::account::client::RestorationStage::Account => StartupStage::Account,
                crate::account::client::RestorationStage::Ready => StartupStage::Devices,
            };
            if self.startup_last != Some((self.catalog_generation, stage)) {
                self.startup_last = Some((self.catalog_generation, stage));
                let _ = self.events.send(GuiEvent::Startup(
                    edition,
                    self.catalog_generation,
                    stage,
                ));
            }
            if refresh_active
                && self.assist_lists_task.is_none()
                && self.next_assist_refresh.is_some()
                && self.logout_task.is_none()
                && (self.assist_operation_task.is_none() || self.assist_operation_is_query)
            {
                let client = Arc::clone(active_client);
                let generation = self.catalog_generation;
                self.assist_lists_generation = generation;
                self.assist_lists_task = Some(tokio::spawn(async move {
                    (generation, client.assist_lists().await)
                }));
                self.next_assist_refresh = None;
            }
            if let Some((error, user_visible)) = self
                .device_sync
                .poll(active_client, &self.events, self.catalog_generation)
                .await
            {
                if active_client.restoration_failed().await {
                    self.allow_load = false;
                    tracing::warn!(?edition, %error, "saved account restoration failed");
                    let _ = self.events.send(GuiEvent::SessionUnavailable(
                        edition,
                        format!(
                            "{}登录恢复未完成，凭据已保留，可点击登录重试：{error:#}",
                            edition.label()
                        ),
                    ));
                    self.device_sync.reset().await;
                    self.client = None;
                    stop_active_signal(&mut self.host_signal).await;
                    return;
                }
                if user_visible {
                    let _ = self.events.send(GuiEvent::Warning(format!(
                        "{}设备同步失败：{error:#}；可手动刷新重试",
                        edition.label()
                    )));
                } else {
                    tracing::warn!(
                        ?edition,
                        error = %format!("{error:#}"),
                        "后台设备同步失败"
                    );
                }
            }
            if self.host_signal.is_none() && !self.presence_stopped {
                let _ = self.events.send(GuiEvent::Host(
                    edition,
                    self.catalog_generation,
                    active_client.host.clone(),
                    Some(active_client.membership.profile()),
                ));
                self.host_signal = Some(ActivePresence::start(Arc::clone(active_client)));
            }
        }
    }

    async fn shutdown(mut self) {
        cancel_startup_media(&mut self.startup_media).await;
        self.cancel_all_auth_tasks().await;
        crate::session::controller::windows::shutdown_edition(self.edition).await;
        crate::features::terminal::relay::shutdown_edition(self.edition).await;
        cancel_operation(&mut self.assist_lists_task).await;
        cancel_operation(&mut self.assist_operation_task).await;
        self.device_sync.reset().await;
        crate::account::reporting::clear(self.edition);
        if let Some(task) = self.mutation_task {
            let _ = task.await;
        }
        if let Some(task) = self.logout_task {
            let _ = task.await;
        }
        stop_active_signal(&mut self.host_signal).await;
        self.guest.close().await;
        self.device_runtime.close().await;
    }
}

fn command_edition(command: &GuiCommand) -> Option<Edition> {
    match command {
        GuiCommand::HostAssist { edition, .. }
        | GuiCommand::RefreshHostAudioDevices { edition, .. }
        | GuiCommand::SaveHostSettings { edition, .. }
        | GuiCommand::View { edition, .. }
        | GuiCommand::Ports { edition, .. }
        | GuiCommand::Files { edition, .. }
        | GuiCommand::Diagnostics { edition, .. }
        | GuiCommand::Terminal { edition, .. }
        | GuiCommand::TerminalStopped { edition, .. }
        | GuiCommand::AppWindows { edition, .. }
        | GuiCommand::Mutate { edition, .. }
        | GuiCommand::Login { edition, .. }
        | GuiCommand::CancelQr(edition, _)
        | GuiCommand::CancelLogin(edition, _)
        | GuiCommand::Logout(edition)
        | GuiCommand::RefreshAssist(edition)
        | GuiCommand::CancelAssistCheck(edition)
        | GuiCommand::AssistOperation { edition, .. } => Some(*edition),
        #[cfg(target_os = "linux")]
        GuiCommand::FuseMount { edition, .. } | GuiCommand::FuseUnmount { edition, .. } => {
            Some(*edition)
        }
        GuiCommand::CancelSms(_)
        | GuiCommand::RequestSms { .. }
        | GuiCommand::LoginSms { .. } => Some(Edition::Domestic),
        GuiCommand::CancelEmail(_)
        | GuiCommand::RequestEmailCode { .. }
        | GuiCommand::LoginEmail { .. }
        | GuiCommand::StartGoogleLogin { .. }
        | GuiCommand::CancelGoogleLogin(_) => Some(Edition::International),
        GuiCommand::Detail(key) => Some(key.edition),
        GuiCommand::Refresh(edition) => *edition,
        GuiCommand::SelectInitialEdition(_)
        | GuiCommand::SetEditions(_)
        | GuiCommand::UpdateMcpSettings(_)
        | GuiCommand::PrepareExit
        | GuiCommand::Shutdown => None,
    }
}

pub(super) async fn gui_worker_loop(
    mut commands: mpsc::UnboundedReceiver<GuiCommand>,
    self_commands: mpsc::UnboundedSender<GuiCommand>,
    events: Sender<GuiEvent>,
    mut foreground: watch::Receiver<bool>,
    resume_resident: bool,
) {
    if resume_resident && crate::platform::host_service::resident::managed() {
        if let Err(error) = crate::platform::host_service::resident::request(
            crate::platform::host_service::resident::Request::Resume,
        )
        .await
        {
            let _ = events.send(GuiEvent::Warning(format!("后台启动失败：{error:#}")));
        }
    }

    let mut workers: [Option<EditionWorker>; 2] = [None, None];
    let mut mcp_settings = crate::mcp::policy::load_local_settings();
    if mcp_settings.http_enabled && mcp_settings.ensure_http_token() {
        let _ = crate::mcp::policy::save_local_settings(&mcp_settings);
    }
    let mcp_engine = crate::mcp::engine::McpEngine::new_gui_hosted_with_policy(
        crate::media::preferences::load().unwrap_or_default(),
        mcp_settings.to_policy_config(),
    );
    let mcp_bridge = match crate::mcp::transport::bridge::BridgeServer::start(
        Arc::clone(&mcp_engine),
        tokio::runtime::Handle::current(),
        mcp_settings.gui_bridge_enabled,
    ) {
        Ok(bridge) => Some(bridge),
        Err(error) => {
            tracing::warn!(%error, "MCP GUI bridge server could not start");
            None
        }
    };
    let spawn_mcp_http = |engine: &Arc<crate::mcp::engine::McpEngine>,
                          settings: &crate::mcp::policy::LocalMcpSettings|
     -> Option<(tokio_util::sync::CancellationToken, tokio::task::JoinHandle<()>)> {
        if !settings.http_enabled {
            crate::mcp::engine::update_gui_runtime_status(|s| {
                s.http_running = false;
                s.http_url = None;
                s.http_error = None;
            });
            return None;
        }
        let bind: std::net::SocketAddr =
            std::net::SocketAddr::from(([127, 0, 0, 1], settings.http_port));
        let url = format!("http://127.0.0.1:{}/mcp", settings.http_port);
        let stop = tokio_util::sync::CancellationToken::new();
        let stop_child = stop.clone();
        let disp: Arc<dyn crate::mcp::engine::RequestDispatcher> =
            Arc::clone(engine) as Arc<dyn crate::mcp::engine::RequestDispatcher>;
        let cfg = crate::mcp::transport::http::HttpConfig {
            bind,
            bearer_token: settings.http_token.clone(),
            policy: settings.to_policy_config(),
        };
        crate::mcp::engine::update_gui_runtime_status(|s| {
            s.http_running = true;
            s.http_url = Some(url.clone());
            s.http_error = None;
        });
        let task = tokio::spawn(async move {
            if let Err(err) = crate::mcp::transport::http::run_http(disp, cfg, stop_child).await {
                tracing::warn!(%err, "GUI-hosted MCP HTTP server exited with error");
                crate::mcp::engine::update_gui_runtime_status(|s| {
                    s.http_running = false;
                    s.http_url = None;
                    s.http_error = Some(format!("{err:#}"));
                });
            } else {
                crate::mcp::engine::update_gui_runtime_status(|s| {
                    s.http_running = false;
                    s.http_url = None;
                });
            }
        });
        Some((stop, task))
    };
    let mut mcp_http = spawn_mcp_http(&mcp_engine, &mcp_settings);
    let mut mcp_synced_generation: Option<String> = None;
    let mut edition_settings = match EditionSettings::resolve_initial() {
        Ok(settings) => settings,
        Err(error) => {
            let _ = events.send(GuiEvent::Warning(format!(
                "读取服务版本配置失败，暂只启用国内版：{error:#}"
            )));
            Some(EditionSettings::default())
        }
    };
    if let Some(settings) = edition_settings {
        let _ = events.send(GuiEvent::EditionsChanged(settings));
        for edition in settings.enabled_editions() {
            workers[edition.index()] =
                EditionWorker::start(edition, self_commands.clone(), events.clone());
        }
    } else {
        let _ = events.send(GuiEvent::NeedsEditionChoice);
    }

    let mut tick = tokio::time::interval(WORKER_TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut resident_mode = crate::platform::host_service::resident::managed();

    loop {
        let command = tokio::select! {
            biased;
            command = commands.recv() => match command {
                Some(command) => Some(command),
                None => break,
            },
            changed = foreground.changed() => {
                if changed.is_err() { break; }
                None
            },
            _ = tick.tick() => None,
        };
        for worker in workers.iter().flatten() {
            worker.touch_ui();
        }
        let mode = crate::platform::host_service::resident::managed();
        if mode != resident_mode {
            for worker in workers.iter_mut().flatten() {
                worker.stop_resident_mode_change().await;
            }
            resident_mode = mode;
        }
        if let Some(command) = command {
            match command {
                GuiCommand::Shutdown => break,
                GuiCommand::PrepareExit => {
                    let update_exit = super::instance::take_update_exit();
                    let result = if crate::platform::host_service::resident::managed() {
                        crate::platform::host_service::resident::pause_for_exit()
                            .await
                            .map_err(|e| format!("{e:#}"))
                    } else if update_exit {
                        let mut exit_result = Ok(());
                        for worker in workers.iter().flatten() {
                            if let Some(current) = &worker.client
                                && let Err(e) = current.host.prepare_update().await
                            {
                                exit_result = Err(format!("{e:#}"));
                                break;
                            }
                        }
                        exit_result
                    } else {
                        Ok(())
                    };
                    let _ = events.send(GuiEvent::ExitReady(result));
                }
                GuiCommand::SelectInitialEdition(edition) => {
                    let settings = EditionSettings::only(edition);
                    match settings.save() {
                        Ok(()) => {
                            edition_settings = Some(settings);
                            let _ = events.send(GuiEvent::EditionsChanged(settings));
                            for item in workers.iter_mut() {
                                if let Some(old) = item.take() {
                                    old.shutdown().await;
                                }
                            }
                            workers[edition.index()] = EditionWorker::start(
                                edition,
                                self_commands.clone(),
                                events.clone(),
                            );
                        }
                        Err(error) => {
                            let _ = events.send(GuiEvent::Warning(format!(
                                "保存服务版本选择失败：{error:#}"
                            )));
                        }
                    }
                }
                GuiCommand::SetEditions(new_settings) => {
                    match new_settings.save() {
                        Ok(()) => {
                            edition_settings = Some(new_settings);
                            let _ = events.send(GuiEvent::EditionsChanged(new_settings));
                            for edition in Edition::ALL {
                                if new_settings.is_enabled(edition) {
                                    if workers[edition.index()].is_none() {
                                        workers[edition.index()] = EditionWorker::start(
                                            edition,
                                            self_commands.clone(),
                                            events.clone(),
                                        );
                                    }
                                } else if let Some(old) = workers[edition.index()].take() {
                                    // 关闭某个版本时只停掉在线状态并保留凭据，再次开启即可恢复。
                                    old.shutdown().await;
                                }
                            }
                        }
                        Err(error) => {
                            let _ = events.send(GuiEvent::Warning(format!(
                                "保存服务版本开关失败：{error:#}"
                            )));
                            if let Some(current) = edition_settings {
                                let _ = events.send(GuiEvent::EditionsChanged(current));
                            }
                        }
                    }
                }
                GuiCommand::UpdateMcpSettings(mut next) => {
                    if next.http_enabled {
                        next.ensure_http_token();
                    }
                    let http_changed = next.http_enabled != mcp_settings.http_enabled
                        || next.http_port != mcp_settings.http_port
                        || next.http_token != mcp_settings.http_token
                        || next.default_profile != mcp_settings.default_profile
                        || next.allow_devices != mcp_settings.allow_devices
                        || next.deny_devices != mcp_settings.deny_devices;
                    if let Some(bridge) = &mcp_bridge {
                        bridge.set_enabled(next.gui_bridge_enabled);
                    }
                    mcp_engine.update_base_policy(next.to_policy_config());
                    if http_changed {
                        if let Some((stop, task)) = mcp_http.take() {
                            stop.cancel();
                            let _ = task.await;
                        }
                        mcp_http = spawn_mcp_http(&mcp_engine, &next);
                    }
                    let _ = crate::mcp::policy::save_local_settings(&next);
                    mcp_settings = next;
                }
                GuiCommand::Refresh(None) => {
                    for worker in workers.iter_mut().flatten() {
                        worker.device_sync.manual_refresh();
                        worker.allow_load = true;
                    }
                }
                other => {
                    if let Some(edition) = command_edition(&other)
                        && let Some(worker) = workers[edition.index()].as_mut()
                    {
                        worker.handle_command(other).await;
                    }
                }
            }
        }

        let refresh_active = *foreground.borrow();
        for worker in workers.iter_mut().flatten() {
            worker.tick(refresh_active).await;
        }
        // 将首个已登录 Edition 的客户端同步给进程级 MCP 引擎。
        let active_client = workers
            .iter()
            .flatten()
            .find_map(|w| w.client.as_ref().cloned());
        let current_gen = active_client
            .as_ref()
            .map(|c| format!("{}:{}", c.edition().code(), c.account_generation()));
        if current_gen != mcp_synced_generation {
            mcp_engine.set_gui_account(
                active_client.clone(),
                active_client.as_ref().map(|c| c.host.clone()),
            );
            mcp_synced_generation = current_gen;
        }
        crate::mcp::engine::update_gui_runtime_status(|s| {
            s.bridge_enabled = mcp_bridge.as_ref().is_some_and(|b| b.is_enabled());
            s.bridge_clients = mcp_bridge.as_ref().map_or(0, |b| b.active_clients());
        });
    }

    if let Some((stop, task)) = mcp_http.take() {
        stop.cancel();
        let _ = task.await;
    }
    drop(mcp_bridge);
    mcp_engine.shutdown().await;
    crate::session::controller::windows::shutdown().await;
    for item in workers {
        if let Some(worker) = item {
            worker.shutdown().await;
        }
    }
}

pub(super) async fn stop_active_signal(active_signal: &mut Option<ActivePresence>) {
    if let Some(signal) = active_signal.take() {
        signal.close().await;
    }
}
