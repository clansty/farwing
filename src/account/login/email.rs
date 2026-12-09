//! 国际版（StarDesk）邮箱验证码登录；仅由显式用户操作触发。

use super::{LoginProgress, PreparedLogin};
use crate::account::api::{ApiFailure, NrdApi};
use crate::account::auth::{KeyringSessionStore, LoginSession, SessionStore};
use crate::account::edition::Edition;
use crate::session::device_session::DeviceHandle;
use anyhow::{Result, bail};
use std::{
    fmt,
    time::{Duration, Instant},
};

pub(crate) const RESEND_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Clone, Eq, PartialEq)]
pub(crate) struct EmailAddress {
    address: String,
}

impl fmt::Debug for EmailAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("EmailAddress(REDACTED)")
    }
}

impl EmailAddress {
    pub(crate) fn parse(input: &str) -> Result<Self> {
        let address = input.trim();
        let Some((local, domain)) = address.split_once('@') else {
            bail!("请输入有效邮箱地址");
        };
        if local.is_empty()
            || domain.is_empty()
            || !domain.contains('.')
            || domain.starts_with('.')
            || domain.ends_with('.')
            || address.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            bail!("请输入有效邮箱地址");
        }
        Ok(Self {
            address: address.to_owned(),
        })
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.address
    }
}

pub(crate) fn validate_code(code: &str) -> Result<()> {
    let code = code.trim();
    if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_alphanumeric()) {
        bail!("请输入 6 位邮箱验证码");
    }
    Ok(())
}

/// 绑定最近发送验证码的邮箱并维护冷却时间，防止重发或改填其他邮箱后直接提交。
#[derive(Default)]
pub(crate) struct EmailGate {
    bound: Option<EmailAddress>,
    resend_at: Option<Instant>,
}

impl EmailGate {
    pub(crate) fn begin_request(&mut self, now: Instant, agreed: bool) -> Result<Instant> {
        if !agreed {
            bail!("请先阅读并同意用户协议和隐私政策");
        }
        if self.resend_at.is_some_and(|at| at > now) {
            bail!("请等待倒计时结束后重试");
        }
        self.bound = None;
        let deadline = now + RESEND_INTERVAL;
        self.resend_at = Some(deadline);
        Ok(deadline)
    }

    pub(crate) fn dispatched(&mut self, email: EmailAddress) {
        self.bound = Some(email);
    }

    pub(crate) fn validate_submission(
        &self,
        email: &EmailAddress,
        code: &str,
        agreed: bool,
    ) -> Result<()> {
        if !agreed {
            bail!("请先阅读并同意用户协议和隐私政策");
        }
        validate_code(code)?;
        if self.bound.as_ref() != Some(email) {
            bail!("请先为当前邮箱获取验证码");
        }
        Ok(())
    }

    pub(crate) fn cancel(&mut self) {
        self.bound = None;
    }

    pub(crate) fn resend_at(&self) -> Option<Instant> {
        self.resend_at
    }
}

pub(crate) struct CodeOutcome {
    pub dispatched: bool,
    pub result: Result<()>,
}

pub(crate) async fn request_code(device: DeviceHandle, email: EmailAddress) -> CodeOutcome {
    let prepared = async {
        NrdApi::for_edition(
            Edition::International,
            device.ensure(false).await?.client_identity()?,
        )
    }
    .await;
    match prepared {
        Ok(api) => CodeOutcome {
            dispatched: true,
            result: api.request_email_code(email.as_str()).await,
        },
        Err(error) => CodeOutcome {
            dispatched: false,
            result: Err(error),
        },
    }
}

pub(crate) async fn prepare_login(
    device: DeviceHandle,
    gate: super::LoginCommitGate,
    email: EmailAddress,
    code: String,
    mut progress: impl FnMut(LoginProgress),
) -> Result<PreparedLogin> {
    let code = code.trim().to_owned();
    validate_code(&code)?;
    let store = KeyringSessionStore::for_edition(Edition::International)?;
    progress(LoginProgress::RegisteringDevice);
    let permit = gate.enter().await?;
    let identity = device.ensure(true).await?;
    let expected = store.load()?;
    let api = NrdApi::for_edition(Edition::International, identity.client_identity()?)?;
    progress(LoginProgress::SubmittingEmail);
    let response = api.login_by_email(email.as_str(), &code).await?;
    if response.code == 1120
        && let Some(previous) = &expected
    {
        store.clear_if_matches(previous)?;
    }
    let login = response.into_data()?;
    let nickname = login.display_nickname();
    let session = LoginSession::new(login.token, login.user_id, nickname)?;
    Ok(PreparedLogin::ConditionalNew {
        edition: Edition::International,
        session,
        expected,
        permit,
    })
}

pub(crate) fn error_message(
    error: &anyhow::Error,
    email: Option<&EmailAddress>,
    code: Option<&str>,
) -> String {
    if let Some(failure) = error.downcast_ref::<ApiFailure>() {
        let mut message = failure.message.clone();
        if let Some(email) = email {
            message = message.replace(email.as_str(), "***");
        }
        if let Some(code) = code.filter(|c| !c.is_empty()) {
            message = message.replace(code, "***");
        }
        let message: String = message
            .chars()
            .filter(|c| !c.is_control())
            .take(160)
            .collect();
        if message.is_empty() {
            format!("请求被拒绝（{}）", failure.code)
        } else {
            format!("{message}（{}）", failure.code)
        }
    } else if error
        .chain()
        .any(|e| e.downcast_ref::<reqwest::Error>().is_some())
    {
        "网络请求未完成，请稍后重试".into()
    } else {
        "登录请求未完成，请重试或使用 Google 登录".into()
    }
}
