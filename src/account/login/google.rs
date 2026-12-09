//! 国际版（StarDesk）Google OAuth 登录编排。

use std::time::Duration;

use anyhow::{Context, Error, Result, bail};
use tokio::time::Instant;

use super::{LoginCommitGate, LoginProgress, PreparedLogin, is_retryable_poll_error};
use crate::account::api::NrdApi;
use crate::account::auth::{KeyringSessionStore, LoginSession, SessionStore};
use crate::account::edition::Edition;
use crate::account::session_restore::{self, RestoreTrigger};
use crate::session::device_session::DeviceHandle;

const OAUTH_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const POLL_INTERVAL: Duration = Duration::from_secs(2);

pub(crate) async fn prepare_login_with_gate<F>(
    device: DeviceHandle,
    gate: LoginCommitGate,
    mut report: F,
) -> Result<PreparedLogin>
where
    F: FnMut(LoginProgress),
{
    let session_store = KeyringSessionStore::for_edition(Edition::International)?;
    report(LoginProgress::RegisteringDevice);
    let identity = device.ensure(true).await?;
    let mut api = NrdApi::for_edition(Edition::International, identity.client_identity()?)?;
    report(LoginProgress::DeviceRegistered);

    if let Some(session) = session_store.load()? {
        report(LoginProgress::ValidatingSavedSession);
        api.set_user_id(Some(session.user_id()))?;
        api.set_bearer_token(Some(session.token()))?;
        match session_restore::restore_user(&api, RestoreTrigger::ExplicitLogin).await {
            Ok(_) => {
                return Ok(PreparedLogin::Restored);
            }
            Err(failure) if failure.invalid_saved_credentials() => {
                session_store.clear_if_matches(&session)?;
                api.set_user_id(None)?;
                api.set_bearer_token(None)?;
            }
            Err(error) => {
                return Err(Error::new(error))
                    .context("无法验证已保存的国际版登录态，已保留原凭据");
            }
        }
    }

    let oauth = api
        .create_third_party_auth_session("google")
        .await?
        .into_data()?;
    if oauth.session_id.is_empty() || oauth.auth_url.is_empty() {
        bail!("StarDesk 第三方登录响应缺少授权链接或会话标识");
    }
    report(LoginProgress::GoogleAuthReady(oauth.auth_url.clone()));
    report(LoginProgress::WaitingForGoogle);

    let deadline = Instant::now() + OAUTH_TIMEOUT;
    let id_token = loop {
        if Instant::now() >= deadline {
            bail!("Google 登录授权已超时，请重试");
        }
        let response = match api.get_third_party_auth_status(&oauth.session_id).await {
            Ok(response) => response,
            Err(error) if is_retryable_poll_error(&error) => {
                tokio::time::sleep(POLL_INTERVAL).await;
                continue;
            }
            Err(error) => return Err(error),
        };
        let status = response.into_data()?;
        match status.status.as_str() {
            "waiting" | "pending" => {
                tokio::time::sleep(POLL_INTERVAL).await;
            }
            "success" => {
                if status.id_token.is_empty() {
                    bail!("Google 授权成功但未返回 id_token");
                }
                break status.id_token;
            }
            "failed" | "expired" | "canceled" => {
                bail!("Google 授权失败或已取消，请重试");
            }
            other => {
                bail!("Google 授权返回了未知状态：{other}");
            }
        }
    };

    let permit = gate.enter().await?;
    api.set_identity(device.ensure(true).await?.client_identity()?);
    let expected = session_store.load()?;
    let login = api.login_by_google_auth(&id_token).await?.into_data()?;
    let nickname = login.display_nickname();
    let session = LoginSession::new(login.token, login.user_id, nickname)?;
    Ok(PreparedLogin::ConditionalNew {
        edition: Edition::International,
        session,
        expected,
        permit,
    })
}
