//! 国际版（StarDesk）邮箱验证码与 Google OAuth 登录表单状态及事件发起。

use super::*;
use crate::account::edition::Edition;
use crate::account::login::email::{self, EmailAddress};

pub(super) struct EmailForm {
    pub generation: u64,
    pub submitting: bool,
    pub status: String,
    pub error: Option<String>,
    pub address: String,
    pub code: String,
    pub agreed: bool,
    pub sending: bool,
    pub resend_at: Option<Instant>,
    pub requested: Option<EmailAddress>,
}

impl Default for EmailForm {
    fn default() -> Self {
        Self {
            generation: 0,
            submitting: false,
            status: String::new(),
            error: None,
            address: String::new(),
            code: String::new(),
            agreed: false,
            sending: false,
            resend_at: None,
            requested: None,
        }
    }
}

impl EmailForm {
    pub fn remaining(&self) -> u64 {
        self.resend_at
            .map(|at| {
                at.saturating_duration_since(Instant::now())
                    .as_secs_f64()
                    .ceil() as u64
            })
            .unwrap_or(0)
    }

    pub fn contact(&self) -> Result<EmailAddress> {
        EmailAddress::parse(&self.address)
    }

    pub fn can_submit(&self) -> bool {
        self.agreed
            && email::validate_code(&self.code).is_ok()
            && self
                .contact()
                .is_ok_and(|addr| self.requested.as_ref() == Some(&addr))
    }

    pub fn cancel(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.submitting = false;
        self.sending = false;
        self.code.clear();
        self.requested = None;
        self.status.clear();
        self.error = None;
    }

    pub fn clear_private(&mut self) {
        self.cancel();
        self.address.clear();
        self.agreed = false;
    }
}

#[derive(Default)]
pub(super) struct GoogleForm {
    pub generation: u64,
    pub running: bool,
    pub auth_url: Option<String>,
    pub opened_browser: bool,
    pub status: String,
    pub error: Option<String>,
}

impl GoogleForm {
    pub fn cancel(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.running = false;
        self.auth_url = None;
        self.opened_browser = false;
        self.status.clear();
        self.error = None;
    }
}

impl DeviceCenterApp {
    pub(super) fn cancel_email_login(&mut self) {
        let edition = Edition::International;
        let generation = {
            let state = self.edition_mut(edition);
            state.email.cancel();
            state.sync_login_running();
            state.login_generation
        };
        let _ = self.worker.commands.send(GuiCommand::CancelEmail(generation));
    }

    pub(super) fn request_email_code(&mut self) {
        if self.has_viewers_for(Edition::International) {
            return;
        }
        let state = self.edition_mut(Edition::International);
        if state.email.sending
            || state.email.submitting
            || state.login_restoring
            || state.logout_pending
            || state.email.remaining() > 0
        {
            return;
        }
        let addr = match state.email.contact() {
            Ok(addr) => addr,
            Err(error) => {
                state.email.status = error.to_string();
                return;
            }
        };
        if !state.email.agreed {
            state.email.status = "请先同意用户协议和隐私政策".into();
            return;
        }
        state.email.cancel();
        state.email.sending = true;
        state.sync_login_running();
        state.email.resend_at = Some(Instant::now() + email::RESEND_INTERVAL);
        state.email.status = "正在发送验证码…".into();
        let generation = state.login_generation;
        let attempt = state.email.generation;
        let agreed = state.email.agreed;
        if self
            .worker
            .commands
            .send(GuiCommand::RequestEmailCode {
                generation,
                attempt,
                email: addr,
                agreed,
            })
            .is_err()
        {
            let state = self.edition_mut(Edition::International);
            state.email.sending = false;
            state.sync_login_running();
            state.email.resend_at = None;
            state.email.status = "登录服务不可用".into();
        }
    }

    pub(super) fn submit_email_login(&mut self) {
        if self.has_viewers_for(Edition::International) {
            return;
        }
        let state = self.edition_mut(Edition::International);
        if state.email.sending
            || state.email.submitting
            || state.login_restoring
            || state.logout_pending
            || !state.email.can_submit()
        {
            return;
        }
        let Ok(addr) = state.email.contact() else {
            return;
        };
        let code = std::mem::take(&mut state.email.code);
        state.email.generation = state.email.generation.wrapping_add(1);
        state.email.submitting = true;
        state.sync_login_running();
        state.email.error = None;
        state.email.status = "正在登录…".into();
        let generation = state.login_generation;
        let attempt = state.email.generation;
        let agreed = state.email.agreed;
        if self
            .worker
            .commands
            .send(GuiCommand::LoginEmail {
                generation,
                attempt,
                email: addr,
                code,
                agreed,
            })
            .is_err()
        {
            let state = self.edition_mut(Edition::International);
            state.email.submitting = false;
            state.sync_login_running();
            state.email.status = "登录服务不可用".into();
        }
    }

    pub(super) fn start_google_login(&mut self) {
        if self.maintenance_busy()
            || self.has_viewers_for(Edition::International)
        {
            return;
        }
        {
            let state = self.edition_mut(Edition::International);
            if state.logout_pending || state.mutation_pending || state.google.running {
                return;
            }
        }
        self.clear_edition_catalog(Edition::International, None, true);
        let (generation, attempt) = {
            let state = self.edition_mut(Edition::International);
            state.devices = None;
            state.google.generation = state.google.generation.wrapping_add(1);
            state.google.running = true;
            state.google.auth_url = None;
            state.google.opened_browser = false;
            state.google.error = None;
            state.google.status = "正在初始化 Google 登录…".into();
            state.login_restoring = false;
            state.sync_login_running();
            (state.login_generation, state.google.generation)
        };
        if self
            .worker
            .commands
            .send(GuiCommand::StartGoogleLogin {
                generation,
                attempt,
            })
            .is_err()
        {
            let state = self.edition_mut(Edition::International);
            state.google.running = false;
            state.sync_login_running();
            state.google.status = "登录服务不可用".into();
            state.google.error = Some("设备后台服务已经停止".into());
        }
    }

    pub(super) fn cancel_google_login(&mut self) {
        let generation = {
            let state = self.edition_mut(Edition::International);
            state.google.cancel();
            state.sync_login_running();
            state.login_generation
        };
        let _ = self
            .worker
            .commands
            .send(GuiCommand::CancelGoogleLogin(generation));
    }
}
