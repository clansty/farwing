use super::*;
use crate::account::edition::Edition;
use crate::account::login::sms::{self, PhoneNumber};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum LoginMethod {
    #[default]
    Qr,
    Phone,
    Email,
    Google,
}

pub(super) struct PhoneForm {
    pub generation: u64,
    pub submitting: bool,
    pub status: String,
    pub error: Option<String>,
    pub country: String,
    pub mobile: String,
    pub code: String,
    pub agreed: bool,
    pub sending: bool,
    pub resend_at: Option<Instant>,
    pub requested: Option<PhoneNumber>,
}
impl Default for PhoneForm {
    fn default() -> Self {
        Self {
            generation: 0,
            submitting: false,
            status: String::new(),
            error: None,
            country: "+86".into(),
            mobile: String::new(),
            code: String::new(),
            agreed: false,
            sending: false,
            resend_at: None,
            requested: None,
        }
    }
}
impl PhoneForm {
    pub fn remaining(&self) -> u64 {
        self.resend_at
            .map(|at| {
                at.saturating_duration_since(Instant::now())
                    .as_secs_f64()
                    .ceil() as u64
            })
            .unwrap_or(0)
    }
    pub fn contact(&self) -> Result<PhoneNumber> {
        PhoneNumber::parse(&self.country, &self.mobile)
    }
    pub fn can_submit(&self) -> bool {
        self.agreed
            && sms::validate_code(&self.code).is_ok()
            && self
                .contact()
                .is_ok_and(|phone| self.requested.as_ref() == Some(&phone))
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
        self.mobile.clear();
        self.agreed = false;
    }
}

impl DeviceCenterApp {
    pub(super) fn cancel_phone_login(&mut self) {
        let generation = {
            let state = self.edition_mut(Edition::Domestic);
            state.phone.cancel();
            state.sync_login_running();
            state.login_generation
        };
        let _ = self.worker.commands.send(GuiCommand::CancelSms(generation));
    }

    pub(super) fn request_sms_code(&mut self) {
        if self.has_viewers_for(Edition::Domestic) {
            return;
        }
        let state = self.edition_mut(Edition::Domestic);
        if state.phone.sending
            || state.phone.submitting
            || state.login_restoring
            || state.logout_pending
            || state.phone.remaining() > 0
        {
            return;
        }
        let phone = match state.phone.contact() {
            Ok(phone) => phone,
            Err(error) => {
                state.phone.status = error.to_string();
                return;
            }
        };
        if !state.phone.agreed {
            state.phone.status = "请先同意用户协议和隐私政策".into();
            return;
        }
        state.phone.cancel();
        state.phone.sending = true;
        state.sync_login_running();
        state.phone.resend_at = Some(Instant::now() + sms::RESEND_INTERVAL);
        state.phone.status = "正在发送验证码…".into();
        let generation = state.login_generation;
        let attempt = state.phone.generation;
        let agreed = state.phone.agreed;
        if self
            .worker
            .commands
            .send(GuiCommand::RequestSms {
                generation,
                attempt,
                phone,
                agreed,
            })
            .is_err()
        {
            let state = self.edition_mut(Edition::Domestic);
            state.phone.sending = false;
            state.sync_login_running();
            state.phone.resend_at = None;
            state.phone.status = "登录服务不可用".into();
        }
    }

    pub(super) fn submit_sms_login(&mut self) {
        if self.has_viewers_for(Edition::Domestic) {
            return;
        }
        let state = self.edition_mut(Edition::Domestic);
        if state.phone.sending
            || state.phone.submitting
            || state.login_restoring
            || state.logout_pending
            || !state.phone.can_submit()
        {
            return;
        }
        let Ok(phone) = state.phone.contact() else {
            return;
        };
        let code = std::mem::take(&mut state.phone.code);
        state.phone.generation = state.phone.generation.wrapping_add(1);
        state.phone.submitting = true;
        state.sync_login_running();
        state.phone.error = None;
        state.phone.status = "正在登录…".into();
        let generation = state.login_generation;
        let attempt = state.phone.generation;
        let agreed = state.phone.agreed;
        if self
            .worker
            .commands
            .send(GuiCommand::LoginSms {
                generation,
                attempt,
                phone,
                code,
                agreed,
            })
            .is_err()
        {
            let state = self.edition_mut(Edition::Domestic);
            state.phone.submitting = false;
            state.sync_login_running();
            state.phone.status = "登录服务不可用".into();
        }
    }
}
