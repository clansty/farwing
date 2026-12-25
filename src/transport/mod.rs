//! Transport ownership and module boundaries.

pub(crate) mod flexfec;
pub(crate) mod http;
pub mod official_receiver;
pub(crate) mod rsfec;
pub mod rtc;
pub(crate) mod rtcp_timing;
pub mod signal;
pub(crate) mod timing;
pub(crate) mod ulpfec;
pub(crate) mod uu_kcp;
pub(crate) mod xor_fec;

/// Android 14+ 把系统根证书迁入 APEX（`/apex/com.android.conscrypt/cacerts`），
/// 扫描两处目录以兼容 Android 10~16，并用 `OnceLock` 缓存避免每次重建客户端重复读盘。
#[cfg(target_os = "android")]
pub(crate) fn load_android_ca_ders() -> &'static [Vec<u8>] {
    use base64::Engine as _;
    static CACHE: std::sync::OnceLock<Vec<Vec<u8>>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| {
        let mut ders = Vec::new();
        for dir in [
            "/apex/com.android.conscrypt/cacerts",
            "/system/etc/security/cacerts",
        ] {
            let Ok(entries) = std::fs::read_dir(dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let Ok(content) = std::fs::read(entry.path()) else {
                    continue;
                };
                let Ok(text) = std::str::from_utf8(&content) else {
                    continue;
                };
                let mut rest = text;
                while let Some(start) = rest.find("-----BEGIN CERTIFICATE-----") {
                    let after = &rest[start + "-----BEGIN CERTIFICATE-----".len()..];
                    let Some(end) = after.find("-----END CERTIFICATE-----") else {
                        break;
                    };
                    let b64: String = after[..end]
                        .bytes()
                        .filter(|b| !b.is_ascii_whitespace())
                        .map(char::from)
                        .collect();
                    if let Ok(der) = base64::engine::general_purpose::STANDARD.decode(&b64) {
                        ders.push(der);
                    }
                    rest = &after[end + "-----END CERTIFICATE-----".len()..];
                }
            }
        }
        ders
    })
}

/// HTTP can start before signaling (for example, the release check).
/// Install the same TLS provider before reqwest constructs its configuration.
pub(crate) fn http_client() -> reqwest::ClientBuilder {
    init_tls();
    let builder = reqwest::Client::builder();
    #[cfg(target_os = "android")]
    let builder = {
        // reqwest 0.13 在 Android 上不允许给默认 platform verifier 追加证书，
        // 使用 tls_certs_only 直接以系统 CA 构建 rustls RootCertStore，避开 JNI 校验器。
        let certs: Vec<reqwest::Certificate> = load_android_ca_ders()
            .iter()
            .filter_map(|der| reqwest::Certificate::from_der(der).ok())
            .collect();
        builder.tls_certs_only(certs)
    };
    builder
}

pub(crate) fn init_tls() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
}
