//! 双版本（国内版 UU 远程 / 国际版 StarDesk）协议配置与持久开关管理。
//!
//! 所有版本相关的域名、签名密钥、包名、RSA 公钥、版本号与存储命名空间都集中在本模块，
//! 避免各业务层直接引用写死的国内版常量导致跨版本串请求或身份混淆。

use std::{fs, path::PathBuf};

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};

#[derive(
    Copy,
    Clone,
    Debug,
    Default,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    ValueEnum,
)]
#[serde(rename_all = "snake_case")]
pub enum Edition {
    #[default]
    Domestic,
    International,
}

pub struct EditionProfile {
    pub endpoints: &'static [&'static str],
    pub ipv4_endpoint: &'static str,
    pub signing_key: &'static [u8],
    pub package_name: &'static str,
    pub default_channel: &'static str,
    pub lang: &'static str,
    pub cnt: &'static str,
    pub client_version: &'static str,
    pub client_version_code: &'static str,
    pub streamer_sdk_version: &'static str,
    pub entitlements_public_key_pkcs1: &'static str,
    pub wallpaper_upload_host: &'static str,
    pub screensaver_media_host_suffixes: &'static [&'static str],
    pub terms_url: &'static str,
    pub privacy_url: &'static str,
}

const DOMESTIC_PROFILE: EditionProfile = EditionProfile {
    endpoints: &[
        "https://api.nrd.nie.163.com",
        "https://api-dcdn.nrd.nie.163.com",
    ],
    ipv4_endpoint: "https://api-ipv4.nrd.nie.163.com",
    signing_key: b"alWiSzXZTLu3WfFnw13uBru3",
    package_name: "com.netease.uuremote",
    default_channel: "gwqd",
    lang: "zh-CN",
    cnt: "zh-CN",
    client_version: crate::protocol::official_version::CLIENT,
    client_version_code: "7252",
    streamer_sdk_version: crate::protocol::official_version::SDK,
    // 4.48.1 / 4.50.0 权益响应验签 RSA 公钥（PKCS#1 DER Base64）
    entitlements_public_key_pkcs1: "MIIBCgKCAQEAxFwOA5SFhnnn3AbEa9IJt3dd7wuyMj3vuowmxM6xHogzjFY96OuwUmyGaBKd91nZla5/lbUZ/6rnsOQGo3TqBbiA4arexZULy129zwvTsA0jz6m6h/xjIxho3YkmAHKcK+AuGXPsy3r9fIqAqRx/VGB5vRtnJ0Hz/K1BZIUJgQAm0zhwqjPPTpQSgi7kWm61sNXwIrsYwetf1sZm0KEevUeBYZvkHCdFvTb0NqsS45VR+XaczUScssMdwkRJSIV8MAjdvx0ldM8u15HdynNUN7zFMuR7buqigCdJAhuVp+ZUFcXT34W05neUR8M4743qVU2Gn7HgpvTvQlyTzDYCGwIDAQAB",
    wallpaper_upload_host: "fp.ps.netease.com",
    screensaver_media_host_suffixes: &["netease.com", "126.net", "127.net", "163.com", "163yun.com"],
    terms_url: "https://adl.netease.com/d/g/uuremote/c/licenseandservice?type=pc&direct=1",
    privacy_url: "https://adl.netease.com/d/g/uuremote/c/privacy?type=pc&direct=1",
};

const INTERNATIONAL_PROFILE: EditionProfile = EditionProfile {
    endpoints: &["https://api.stardesk.net"],
    ipv4_endpoint: "https://api.stardesk.net",
    signing_key: b"yT0jX2iW3fQ7aB1wW7eM8cS6",
    package_name: "com.stardesk",
    default_channel: "nochannel",
    lang: "en-US",
    cnt: "en-US",
    client_version: "2.0.1.283",
    client_version_code: "283",
    streamer_sdk_version: "V4.9.1",
    // StarDesk 2.0.1.283 正式环境响应验签公钥（从 SubjectPublicKeyInfo 剥离算法头后的 PKCS#1 DER Base64，用于 ring RSA_PKCS1 验证）
    entitlements_public_key_pkcs1: "MIIBCgKCAQEAmhr/0NJK9xfOGhNiN0EGPpK/Kd3uyx1KOJF6WN2RnCEfRdogAw4uv6lOoJyLB0SvkPDlrpNUTIuMY9jbyrIINScVTYCm+T8aP546lJlz+EzV4n+989LC9LMMyB0oK3Gcr8uWi1gocrz+ed3frgko8UbfVurH1foHHfZu0ieskRownbEhpaoWhO4ej3OhPk5HyDHqy4qglCBr3OKfgjM2r8T2wZ9Lu7G7fZfSbrnqY31gyLHgwvdJnJiQnGOUKrMxRMOwehrLOV3YIfec2LCMT7s1nqQ137owscSgGGdiO5aSAUS3BaYRU+cCwNhOw3Nnq9jpYqtHB/7q/zZNw692QQIDAQAB",
    wallpaper_upload_host: "fp.guinfra.com",
    screensaver_media_host_suffixes: &["guinfra.com", "stardesk.net"],
    terms_url: "https://www.stardesk.net/license/user-agreement",
    privacy_url: "https://www.stardesk.net/license/privacy-policy",
};

impl Edition {
    pub const ALL: [Self; 2] = [Self::Domestic, Self::International];

    pub const fn index(self) -> usize {
        match self {
            Self::Domestic => 0,
            Self::International => 1,
        }
    }

    pub const fn other(self) -> Self {
        match self {
            Self::Domestic => Self::International,
            Self::International => Self::Domestic,
        }
    }

    pub const fn code(self) -> &'static str {
        match self {
            Self::Domestic => "domestic",
            Self::International => "international",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Domestic => "国内版",
            Self::International => "国际版",
        }
    }

    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Domestic => "国内",
            Self::International => "国际",
        }
    }

    pub const fn brand_name(self) -> &'static str {
        match self {
            Self::Domestic => "UU 远程",
            Self::International => "StarDesk",
        }
    }

    /// 保持国内版历史账号存储键名完全不变，仅为国际版增加前缀隔离，确保老用户无损升级。
    pub fn scoped_account_key(self, user_id: &str) -> String {
        match self {
            Self::Domestic => user_id.to_owned(),
            Self::International => format!("intl:{user_id}"),
        }
    }

    /// 国内版设备标签沿用裸 device_id，国际版增加前缀避免双端 device_id 碰撞。
    pub fn tag_key(self, device_id: &str) -> String {
        match self {
            Self::Domestic => device_id.to_owned(),
            Self::International => format!("intl:{device_id}"),
        }
    }

    pub const fn profile(self) -> &'static EditionProfile {
        match self {
            Self::Domestic => &DOMESTIC_PROFILE,
            Self::International => &INTERNATIONAL_PROFILE,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct DeviceKey {
    pub edition: Edition,
    pub id: String,
}

impl DeviceKey {
    pub fn new(edition: Edition, id: impl Into<String>) -> Self {
        Self {
            edition,
            id: id.into(),
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditionSettings {
    pub domestic: bool,
    pub international: bool,
}

impl Default for EditionSettings {
    fn default() -> Self {
        Self {
            domestic: true,
            international: false,
        }
    }
}

impl EditionSettings {
    pub fn only(edition: Edition) -> Self {
        match edition {
            Edition::Domestic => Self {
                domestic: true,
                international: false,
            },
            Edition::International => Self {
                domestic: false,
                international: true,
            },
        }
    }

    pub fn is_enabled(self, edition: Edition) -> bool {
        match edition {
            Edition::Domestic => self.domestic,
            Edition::International => self.international,
        }
    }

    pub fn can_disable(self, edition: Edition) -> bool {
        self.is_enabled(edition) && self.is_enabled(edition.other())
    }

    pub fn with_enabled(mut self, edition: Edition, enabled: bool) -> Result<Self> {
        match edition {
            Edition::Domestic => self.domestic = enabled,
            Edition::International => self.international = enabled,
        }
        if !self.domestic && !self.international {
            bail!("至少需要启用一个服务版本");
        }
        Ok(self)
    }

    pub fn enabled_editions(self) -> Vec<Edition> {
        Edition::ALL
            .into_iter()
            .filter(|edition| self.is_enabled(*edition))
            .collect()
    }

    pub fn dual_enabled(self) -> bool {
        self.domestic && self.international
    }

    pub fn first_enabled(self) -> Edition {
        if self.domestic {
            Edition::Domestic
        } else {
            Edition::International
        }
    }

    fn path() -> Result<PathBuf> {
        Ok(crate::platform::paths::local_app_data()
            .context("找不到本地应用数据目录")?
            .join("OpenUUYC")
            .join("editions.json"))
    }

    pub fn load() -> Result<Option<Self>> {
        let path = Self::path()?;
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| format!("读取版本设置失败：{}", path.display()));
            }
        };
        let settings: Self =
            serde_json::from_slice(&bytes).context("版本设置文件格式无效，未覆盖原配置")?;
        if !settings.domestic && !settings.international {
            bail!("版本设置文件无效：不能同时关闭国内版和国际版");
        }
        Ok(Some(settings))
    }

    pub fn save(&self) -> Result<()> {
        if !self.domestic && !self.international {
            bail!("至少需要启用一个服务版本");
        }
        let path = Self::path()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("创建配置目录失败：{}", parent.display()))?;
        }
        let data = serde_json::to_vec_pretty(self).context("序列化版本设置失败")?;
        let temp = path.with_extension("json.tmp");
        fs::write(&temp, &data)
            .with_context(|| format!("写入临时版本设置失败：{}", temp.display()))?;
        fs::rename(&temp, &path)
            .with_context(|| format!("保存版本设置失败：{}", path.display()))?;
        Ok(())
    }

    /// 首次运行时优先读取持久化版本开关；若不存在，则探测是否已有旧版国内/国际登录凭据。
    /// 已有凭据的老用户会自动生成配置并直接恢复，仅全新安装才返回 `None` 进入选版界面。
    pub fn resolve_initial() -> Result<Option<Self>> {
        if let Some(settings) = Self::load()? {
            return Ok(Some(settings));
        }
        use crate::account::auth::{KeyringSessionStore, SessionStore};
        let mut settings = Self {
            domestic: false,
            international: false,
        };
        for edition in Edition::ALL {
            if KeyringSessionStore::for_edition(edition)?
                .load()?
                .is_some()
            {
                match edition {
                    Edition::Domestic => settings.domestic = true,
                    Edition::International => settings.international = true,
                }
            }
        }
        if !settings.domestic && !settings.international {
            return Ok(None);
        }
        settings.save()?;
        Ok(Some(settings))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;

    #[test]
    fn edition_profiles_are_strictly_isolated() {
        let cn = Edition::Domestic.profile();
        let intl = Edition::International.profile();
        assert_ne!(cn.endpoints, intl.endpoints);
        assert_ne!(cn.ipv4_endpoint, intl.ipv4_endpoint);
        assert_ne!(cn.signing_key, intl.signing_key);
        assert_ne!(cn.package_name, intl.package_name);
        assert_ne!(cn.default_channel, intl.default_channel);
        assert_ne!(cn.client_version, intl.client_version);
        assert_ne!(cn.streamer_sdk_version, intl.streamer_sdk_version);
        assert_ne!(
            cn.entitlements_public_key_pkcs1,
            intl.entitlements_public_key_pkcs1
        );
        assert_ne!(cn.wallpaper_upload_host, intl.wallpaper_upload_host);
        assert!(
            cn.screensaver_media_host_suffixes
                .iter()
                .all(|s| !intl.screensaver_media_host_suffixes.contains(s))
        );
        assert_ne!(cn.terms_url, intl.terms_url);
        assert_ne!(cn.privacy_url, intl.privacy_url);
    }

    #[test]
    fn international_pkcs1_public_key_has_expected_der_length() {
        let key = base64::engine::general_purpose::STANDARD
            .decode(Edition::International.profile().entitlements_public_key_pkcs1)
            .expect("valid base64");
        assert_eq!(key.len(), 270);
    }

    #[test]
    fn edition_settings_require_at_least_one_enabled() {
        let only_cn = EditionSettings::only(Edition::Domestic);
        assert!(!only_cn.can_disable(Edition::Domestic));
        assert!(only_cn.with_enabled(Edition::Domestic, false).is_err());
        let both = only_cn
            .with_enabled(Edition::International, true)
            .expect("enable both");
        assert!(both.dual_enabled());
        assert!(both.can_disable(Edition::Domestic));
        assert!(both.can_disable(Edition::International));
    }

    #[test]
    fn account_and_tag_keys_preserve_domestic_and_prefix_international() {
        assert_eq!(Edition::Domestic.scoped_account_key("u123"), "u123");
        assert_eq!(
            Edition::International.scoped_account_key("u123"),
            "intl:u123"
        );
        assert_eq!(Edition::Domestic.tag_key("aeaw1234"), "aeaw1234");
        assert_eq!(Edition::International.tag_key("aeaw1234"), "intl:aeaw1234");
    }
}
