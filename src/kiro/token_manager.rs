//! Token 管理模块
//!
//! 负责 Token 过期检测和刷新，支持 Social 和 IdC 认证方式
//! 支持单凭据 (TokenManager) 和多凭据 (MultiTokenManager) 管理

use anyhow::bail;
use chrono::{DateTime, Duration, Utc};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex as TokioMutex;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::{Duration as StdDuration, Instant};

use crate::http_client::{ProxyConfig, build_client};
use crate::kiro::machine_id;
use crate::kiro::model::credentials::KiroCredentials;
use crate::kiro::model::token_refresh::{
    ExternalIdpRefreshResponse, IdcRefreshRequest, IdcRefreshResponse,
    ListAvailableProfilesResponse, RefreshRequest, RefreshResponse,
};
use crate::kiro::model::usage_limits::UsageLimitsResponse;
use crate::model::config::Config;
use crate::model::credential_event::{CredentialEvent, CredentialEventStore, CredentialEventType};

/// Token 管理器
///
/// 负责管理凭据和 Token 的自动刷新
pub struct TokenManager {
    config: Config,
    credentials: KiroCredentials,
    proxy: Option<ProxyConfig>,
}

impl TokenManager {
    /// 创建新的 TokenManager 实例
    pub fn new(config: Config, credentials: KiroCredentials, proxy: Option<ProxyConfig>) -> Self {
        Self {
            config,
            credentials,
            proxy,
        }
    }

    /// 获取凭据的引用
    pub fn credentials(&self) -> &KiroCredentials {
        &self.credentials
    }

    /// 获取配置的引用
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// 确保获取有效的访问 Token
    ///
    /// 如果 Token 过期或即将过期，会自动刷新
    pub async fn ensure_valid_token(&mut self) -> anyhow::Result<String> {
        if is_token_expired(&self.credentials) || is_token_expiring_soon(&self.credentials) {
            self.credentials =
                refresh_token(&self.credentials, &self.config, self.proxy.as_ref()).await?;

            // 刷新后再次检查 token 时间有效性
            if is_token_expired(&self.credentials) {
                anyhow::bail!("刷新后的 Token 仍然无效或已过期");
            }
        }

        let token = self
            .credentials
            .access_token
            .clone()
            .ok_or_else(|| anyhow::anyhow!("没有可用的 accessToken"))?;

        if self.credentials.needs_profile_arn_resolution() {
            match resolve_profile_arn(&self.credentials, &self.config, &token, self.proxy.as_ref())
                .await
            {
                Ok(profile_arn) => {
                    tracing::info!("单凭据自动获取 profileArn: {}", profile_arn);
                    self.credentials.profile_arn = Some(profile_arn);
                }
                Err(err) if !self.credentials.is_external_idp() => {
                    tracing::warn!("单凭据未能自动获取 profileArn，将继续使用原凭据: {}", err);
                }
                Err(err) => return Err(err),
            }
        }

        Ok(token)
    }

    /// 获取使用额度信息
    ///
    /// 调用 getUsageLimits API 查询当前账户的使用额度
    pub async fn get_usage_limits(&mut self) -> anyhow::Result<UsageLimitsResponse> {
        let token = self.ensure_valid_token().await?;
        get_usage_limits(&self.credentials, &self.config, &token, self.proxy.as_ref()).await
    }
}

/// 检查 Token 是否在指定时间内过期
pub(crate) fn is_token_expiring_within(
    credentials: &KiroCredentials,
    minutes: i64,
) -> Option<bool> {
    credentials
        .expires_at
        .as_ref()
        .and_then(|expires_at| DateTime::parse_from_rfc3339(expires_at).ok())
        .map(|expires| expires <= Utc::now() + Duration::minutes(minutes))
}

/// 检查 Token 是否已过期（提前 5 分钟判断）
pub(crate) fn is_token_expired(credentials: &KiroCredentials) -> bool {
    is_token_expiring_within(credentials, 5).unwrap_or(true)
}

/// 检查 Token 是否即将过期（10分钟内）
pub(crate) fn is_token_expiring_soon(credentials: &KiroCredentials) -> bool {
    is_token_expiring_within(credentials, 10).unwrap_or(false)
}

fn can_trust_imported_access_token(credentials: &KiroCredentials) -> bool {
    credentials.is_external_idp()
        && credentials
            .access_token
            .as_deref()
            .is_some_and(|token| token.trim().len() > 100)
        && !is_token_expired(credentials)
        && !is_token_expiring_soon(credentials)
}

fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let result = hasher.finalize();
    format!("{:x}", result)
}

/// 验证 refreshToken 的基本有效性
pub(crate) fn validate_refresh_token(credentials: &KiroCredentials) -> anyhow::Result<()> {
    let refresh_token = credentials
        .refresh_token
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("缺少 refreshToken"))?;

    if refresh_token.is_empty() {
        bail!("refreshToken 为空");
    }

    if refresh_token.len() < 100 || refresh_token.ends_with("...") || refresh_token.contains("...")
    {
        bail!(
            "refreshToken 已被截断（长度: {} 字符）。\n\
             这通常是 Kiro IDE 为了防止凭证被第三方工具使用而故意截断的。",
            refresh_token.len()
        );
    }

    Ok(())
}

/// 刷新 Token
pub(crate) async fn refresh_token(
    credentials: &KiroCredentials,
    config: &Config,
    proxy: Option<&ProxyConfig>,
) -> anyhow::Result<KiroCredentials> {
    validate_refresh_token(credentials)?;

    // 根据 auth_method 选择主刷新方式；未显式指定时按 clientId/clientSecret 猜测。
    let primary = resolve_primary_auth_method(credentials);

    match refresh_with_auth_method(&primary, credentials, config, proxy).await {
        Ok(creds) => Ok(creds),
        Err(primary_err) => {
            // 互备回退：导入源给的 authMethod 并不总能反映 refreshToken 的真实刷新端点
            // （例如 BuilderId 账号被标成 social，其 token 实际需走 AWS OIDC）。
            // 主方式命中「端点不匹配」类错误时改走互补端点重试一次，并把真正生效的
            // auth_method 写回。对限流/5xx 等瞬时错误不回退。
            match fallback_auth_method(&primary, credentials) {
                Some(fallback) if is_endpoint_mismatch_error(&primary_err) => {
                    tracing::warn!(
                        "Token 以 {} 方式刷新失败（疑似端点不匹配），回退到 {} 重试: {}",
                        primary,
                        fallback,
                        primary_err
                    );
                    match refresh_with_auth_method(fallback, credentials, config, proxy).await {
                        Ok(mut creds) => {
                            creds.auth_method = Some(fallback.to_string());
                            tracing::info!(
                                "Token 回退到 {} 方式刷新成功，auth_method 已修正",
                                fallback
                            );
                            Ok(creds)
                        }
                        Err(fallback_err) => Err(anyhow::anyhow!(
                            "{}（回退到 {} 方式刷新同样失败: {}）",
                            primary_err,
                            fallback,
                            fallback_err
                        )),
                    }
                }
                _ => Err(primary_err),
            }
        }
    }
}

/// 解析主刷新方式：优先凭据显式 `auth_method`，否则按是否具备 clientId/clientSecret 猜测。
fn resolve_primary_auth_method(credentials: &KiroCredentials) -> String {
    credentials
        .auth_method
        .as_deref()
        .map(|m| m.to_string())
        .unwrap_or_else(|| {
            if credentials.client_id.is_some() && credentials.client_secret.is_some() {
                "idc".to_string()
            } else {
                "social".to_string()
            }
        })
}

/// social 与 idc 互为回退候选；external_idp / api_key 不参与回退。
/// - social → idc：需同时具备 clientId + clientSecret（否则 idc 刷新必然缺参失败）
/// - idc/builder-id/iam → social：social 刷新只需 refreshToken，可直接尝试
fn fallback_auth_method(primary: &str, credentials: &KiroCredentials) -> Option<&'static str> {
    if primary.eq_ignore_ascii_case("external_idp")
        || primary.eq_ignore_ascii_case("external-idp")
        || primary.eq_ignore_ascii_case("api_key")
    {
        return None;
    }
    let is_idc = primary.eq_ignore_ascii_case("idc")
        || primary.eq_ignore_ascii_case("builder-id")
        || primary.eq_ignore_ascii_case("iam");
    if is_idc {
        Some("social")
    } else if credentials.client_id.is_some() && credentials.client_secret.is_some() {
        Some("idc")
    } else {
        None
    }
}

/// 判断刷新错误是否属于「认证端点不匹配」类（值得切换端点重试），而非限流/服务器
/// 错误（那类应保持原端点等待恢复，切换端点无益）。
fn is_endpoint_mismatch_error(err: &anyhow::Error) -> bool {
    let msg = err.to_string();
    if msg.contains("429") || msg.contains("限流") || msg.contains("服务器错误") {
        return false;
    }
    msg.contains("400")
        || msg.contains("401")
        || msg.contains("invalid_grant")
        || msg.contains("invalid_client")
        || msg.contains("invalid_request")
        || msg.contains("Bad credentials")
}

/// 按给定认证方式分派到对应的刷新实现。
async fn refresh_with_auth_method(
    auth_method: &str,
    credentials: &KiroCredentials,
    config: &Config,
    proxy: Option<&ProxyConfig>,
) -> anyhow::Result<KiroCredentials> {
    if auth_method.eq_ignore_ascii_case("external_idp")
        || auth_method.eq_ignore_ascii_case("external-idp")
    {
        refresh_external_idp_token(credentials, config, proxy).await
    } else if auth_method.eq_ignore_ascii_case("idc")
        || auth_method.eq_ignore_ascii_case("builder-id")
        || auth_method.eq_ignore_ascii_case("iam")
    {
        refresh_idc_token(credentials, config, proxy).await
    } else {
        refresh_social_token(credentials, config, proxy).await
    }
}

/// 刷新 External IdP Token
///
/// Enterprise SSO（如 Microsoft 365 / Entra ID）拿到的是企业 IdP 签发的 OAuth2
/// token，必须回到 IdP 的 token endpoint 使用标准 refresh_token grant 刷新。
/// 这是 public client 流程，不携带 client_secret。
async fn refresh_external_idp_token(
    credentials: &KiroCredentials,
    config: &Config,
    proxy: Option<&ProxyConfig>,
) -> anyhow::Result<KiroCredentials> {
    tracing::info!("正在刷新 External IdP Token...");

    let refresh_token = credentials.refresh_token.as_ref().unwrap();
    let client_id = credentials
        .client_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("external_idp 刷新需要 clientId"))?;
    let token_endpoint = credentials
        .token_endpoint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("external_idp 刷新需要 tokenEndpoint"))?;
    let scopes = credentials
        .scopes
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let mut form = vec![
        ("client_id", client_id),
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token.as_str()),
    ];
    if let Some(scopes) = scopes {
        form.push(("scope", scopes));
    }

    let client = build_client(proxy, 60, config.tls_backend)?;
    let response = client
        .post(token_endpoint)
        .header("Accept", "application/json")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .form(&form)
        .send()
        .await?;

    let status = response.status();
    let body_text = response.text().await.unwrap_or_default();
    let parsed: Result<ExternalIdpRefreshResponse, _> = serde_json::from_str(&body_text);

    let data = match parsed {
        Ok(data) => data,
        Err(e) if status.is_success() => {
            bail!("External IdP Token 响应解析失败: {} {}", e, body_text)
        }
        Err(_) => ExternalIdpRefreshResponse {
            access_token: None,
            refresh_token: None,
            expires_in: None,
            error: None,
            error_description: None,
        },
    };

    let access_token = data.access_token.unwrap_or_default();
    if !status.is_success() || access_token.trim().is_empty() {
        if let Some(error) = data.error {
            let desc = data.error_description.unwrap_or_default();
            bail!(
                "External IdP Token 刷新失败: {} {}: {} {}",
                status,
                error,
                desc,
                body_text
            );
        }
        bail!("External IdP Token 刷新失败: {} {}", status, body_text);
    }

    let mut new_credentials = credentials.clone();
    new_credentials.access_token = Some(access_token);

    if let Some(new_refresh_token) = data.refresh_token.filter(|rt| !rt.trim().is_empty()) {
        new_credentials.refresh_token = Some(new_refresh_token);
    }

    if let Some(expires_in) = data.expires_in {
        let expires_at = Utc::now() + Duration::seconds(expires_in);
        new_credentials.expires_at = Some(expires_at.to_rfc3339());
    }

    Ok(new_credentials)
}

/// 刷新 Social Token
async fn refresh_social_token(
    credentials: &KiroCredentials,
    config: &Config,
    proxy: Option<&ProxyConfig>,
) -> anyhow::Result<KiroCredentials> {
    tracing::info!("正在刷新 Social Token...");

    let refresh_token = credentials.refresh_token.as_ref().unwrap();
    // 优先级：凭据.auth_region > 凭据.region > config.auth_region > config.region
    let region = credentials.effective_auth_region(config);

    let refresh_url = format!("https://prod.{}.auth.desktop.kiro.dev/refreshToken", region);
    let refresh_domain = format!("prod.{}.auth.desktop.kiro.dev", region);
    let machine_id = machine_id::generate_from_credentials(credentials, config)
        .ok_or_else(|| anyhow::anyhow!("无法生成 machineId"))?;
    let kiro_version = &config.kiro_version;

    let client = build_client(proxy, 60, config.tls_backend)?;
    let body = RefreshRequest {
        refresh_token: refresh_token.to_string(),
    };

    let response = client
        .post(&refresh_url)
        .header("Accept", "application/json, text/plain, */*")
        .header("Content-Type", "application/json")
        .header(
            "User-Agent",
            format!("KiroIDE-{}-{}", kiro_version, machine_id),
        )
        .header("Accept-Encoding", "gzip, compress, deflate, br")
        .header("host", &refresh_domain)
        .header("Connection", "close")
        .json(&body)
        .send()
        .await?;

    let status = response.status();
    if !status.is_success() {
        let body_text = response.text().await.unwrap_or_default();
        let error_msg = match status.as_u16() {
            401 => "OAuth 凭证已过期或无效，需要重新认证",
            403 => "权限不足，无法刷新 Token",
            429 => "请求过于频繁，已被限流",
            500..=599 => "服务器错误，AWS OAuth 服务暂时不可用",
            _ => "Token 刷新失败",
        };
        bail!("{}: {} {}", error_msg, status, body_text);
    }

    let data: RefreshResponse = response.json().await?;

    let mut new_credentials = credentials.clone();
    new_credentials.access_token = Some(data.access_token);

    if let Some(new_refresh_token) = data.refresh_token {
        new_credentials.refresh_token = Some(new_refresh_token);
    }

    if let Some(profile_arn) = data.profile_arn {
        new_credentials.profile_arn = Some(profile_arn);
    }

    if let Some(expires_in) = data.expires_in {
        let expires_at = Utc::now() + Duration::seconds(expires_in);
        new_credentials.expires_at = Some(expires_at.to_rfc3339());
    }

    Ok(new_credentials)
}

/// IdC Token 刷新所需的 x-amz-user-agent header
const IDC_AMZ_USER_AGENT: &str = "aws-sdk-js/3.738.0 ua/2.1 os/other lang/js md/browser#unknown_unknown api/sso-oidc#3.738.0 m/E KiroIDE";

/// Kiro auth token 文件的 region 字段结构
#[derive(Debug, Deserialize)]
struct KiroAuthTokenFile {
    #[serde(default)]
    region: Option<String>,
}

/// 从 ~/.aws/sso/cache/kiro-auth-token.json 读取 region 字段
fn read_region_from_kiro_auth_token() -> Option<String> {
    let home = dirs::home_dir()?;
    let path = home.join(".aws/sso/cache/kiro-auth-token.json");
    let content = std::fs::read_to_string(&path).ok()?;
    let token_file: KiroAuthTokenFile = serde_json::from_str(&content).ok()?;
    let region = token_file.region.filter(|r| !r.is_empty());
    if let Some(ref r) = region {
        tracing::debug!("从 kiro-auth-token.json 读取到 region: {}", r);
    }
    region
}

/// 从 IdC `clientId` 内嵌的数据解析出 AWS region。
///
/// AWS SSO OIDC `RegisterClient` 返回的 `clientId` 形如
/// `base64(<随机字节> + "<region>")`，整体 base64 解码后末尾是形如
/// `eu-central-1` 的可见 ASCII。
fn region_from_client_id(client_id: &str) -> Option<String> {
    use base64::Engine;

    let trimmed = client_id.trim().trim_end_matches('=');
    if trimmed.is_empty() {
        return None;
    }
    // 补齐 base64 填充后整体解码
    let padded = match trimmed.len() % 4 {
        0 => trimmed.to_string(),
        rem => {
            let mut s = String::with_capacity(trimmed.len() + (4 - rem));
            s.push_str(trimmed);
            s.extend(std::iter::repeat_n('=', 4 - rem));
            s
        }
    };
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(padded.as_bytes())
        .ok()?;

    // 取末尾连续的 region 合法字符 [a-z0-9-]（严格 ASCII，避免误吞前缀随机字节）
    let mut tail_bytes: Vec<u8> = decoded
        .iter()
        .rev()
        .take_while(|&&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        .copied()
        .collect();
    tail_bytes.reverse();
    let tail: String = tail_bytes.into_iter().map(|b| b as char).collect();

    // 取最长的、形如 AWS region 的后缀（i 从 0 递增，先命中的即最长）
    (0..tail.len())
        .map(|i| &tail[i..])
        .find(|s| is_aws_region(s))
        .map(|s| s.to_string())
}

/// 判断字符串是否形如 AWS region，例如 `eu-central-1` / `us-east-1` / `ap-southeast-2`。
fn is_aws_region(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    if parts.len() < 3 {
        return false;
    }
    let first = parts[0];
    let last = parts[parts.len() - 1];
    first.len() == 2
        && first.bytes().all(|b| b.is_ascii_lowercase())
        && !last.is_empty()
        && last.bytes().all(|b| b.is_ascii_digit())
        && parts[1..parts.len() - 1]
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_lowercase()))
}

/// 刷新 IdC Token (AWS SSO OIDC)
async fn refresh_idc_token(
    credentials: &KiroCredentials,
    config: &Config,
    proxy: Option<&ProxyConfig>,
) -> anyhow::Result<KiroCredentials> {
    tracing::info!("正在刷新 IdC Token...");

    let refresh_token = credentials.refresh_token.as_ref().unwrap();
    let client_id = credentials
        .client_id
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("IdC 刷新需要 clientId"))?;
    let client_secret = credentials
        .client_secret
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("IdC 刷新需要 clientSecret"))?;

    // Region 优先级（IdC token 刷新）：
    //   凭据.auth_region > 凭据.region > clientId 内嵌 region（IdC 权威来源）
    //   > config.auth_region > 本机 kiro-auth-token.json > config.region
    //
    // clientId 自带其注册区域，导入时即使未显式配置 region，也能避免误用全局默认
    // region / 本机 IDE 的无关 region，从而避免向错误端点刷新导致的 `400 invalid_request`。
    let region: String = credentials
        .auth_region
        .clone()
        .or_else(|| credentials.region.clone())
        .or_else(|| {
            let r = region_from_client_id(client_id);
            if let Some(ref reg) = r {
                tracing::info!("IdC region 由 clientId 解析得到: {}", reg);
            }
            r
        })
        .or_else(|| config.auth_region.clone())
        .or_else(read_region_from_kiro_auth_token)
        .unwrap_or_else(|| config.region.clone());
    let refresh_url = format!("https://oidc.{}.amazonaws.com/token", region);

    let client = build_client(proxy, 60, config.tls_backend)?;
    let body = IdcRefreshRequest {
        client_id: client_id.to_string(),
        client_secret: client_secret.to_string(),
        refresh_token: refresh_token.to_string(),
        grant_type: "refresh_token".to_string(),
    };

    let response = client
        .post(&refresh_url)
        .header("Content-Type", "application/json")
        .header("Host", format!("oidc.{}.amazonaws.com", region))
        .header("Connection", "keep-alive")
        .header("x-amz-user-agent", IDC_AMZ_USER_AGENT)
        .header("Accept", "*/*")
        .header("Accept-Language", "*")
        .header("sec-fetch-mode", "cors")
        .header("User-Agent", "node")
        .header("Accept-Encoding", "br, gzip, deflate")
        .json(&body)
        .send()
        .await?;

    let status = response.status();
    if !status.is_success() {
        let body_text = response.text().await.unwrap_or_default();
        let error_msg = match status.as_u16() {
            401 => "IdC 凭证已过期或无效，需要重新认证",
            403 => "权限不足，无法刷新 Token",
            429 => "请求过于频繁，已被限流",
            500..=599 => "服务器错误，AWS OIDC 服务暂时不可用",
            _ => "IdC Token 刷新失败",
        };
        bail!("{}: {} {}", error_msg, status, body_text);
    }

    let data: IdcRefreshResponse = response.json().await?;

    let mut new_credentials = credentials.clone();
    new_credentials.access_token = Some(data.access_token);

    if let Some(new_refresh_token) = data.refresh_token {
        new_credentials.refresh_token = Some(new_refresh_token);
    }

    if let Some(expires_in) = data.expires_in {
        let expires_at = Utc::now() + Duration::seconds(expires_in);
        new_credentials.expires_at = Some(expires_at.to_rfc3339());
    }

    if let Some(profile_arn) = data.profile_arn {
        new_credentials.profile_arn = Some(profile_arn);
    }

    Ok(new_credentials)
}

/// getUsageLimits API 所需的 x-amz-user-agent header 前缀
const USAGE_LIMITS_AMZ_USER_AGENT_PREFIX: &str = "aws-sdk-js/1.0.0";
const LIST_AVAILABLE_PROFILES_TARGET: &str = "AmazonCodeWhispererService.ListAvailableProfiles";

const DEFAULT_KIRO_PROFILE_REGIONS: &[&str] = &["us-east-1", "eu-central-1"];

fn push_unique_region(regions: &mut Vec<String>, region: impl AsRef<str>) {
    let region = region.as_ref().trim();
    if region.is_empty() || regions.iter().any(|r| r == region) {
        return;
    }
    regions.push(region.to_string());
}

fn should_probe_profile_fallback_regions(credentials: &KiroCredentials) -> bool {
    credentials.is_external_idp()
        || credentials.needs_profile_arn_resolution()
        || (credentials
            .api_region
            .as_deref()
            .unwrap_or_default()
            .trim()
            .is_empty()
            && credentials
                .region
                .as_deref()
                .unwrap_or_default()
                .trim()
                .is_empty()
            && credentials
                .auth_region
                .as_deref()
                .unwrap_or_default()
                .trim()
                .is_empty())
}

fn profile_region_candidates(credentials: &KiroCredentials, config: &Config) -> Vec<String> {
    let mut regions = Vec::new();
    if let Some(region) = credentials.api_region.as_deref() {
        push_unique_region(&mut regions, region);
    }
    if let Some(region) = credentials.region.as_deref() {
        push_unique_region(&mut regions, region);
    }
    if let Some(region) = credentials.auth_region.as_deref() {
        push_unique_region(&mut regions, region);
    }
    push_unique_region(&mut regions, config.effective_api_region());

    if should_probe_profile_fallback_regions(credentials) {
        if let Ok(env_regions) = std::env::var("KIRO_PROFILE_REGIONS") {
            for region in env_regions.split(',') {
                push_unique_region(&mut regions, region);
            }
        } else {
            for region in DEFAULT_KIRO_PROFILE_REGIONS {
                push_unique_region(&mut regions, region);
            }
        }
    }

    regions
}

fn list_available_profiles_endpoint(region: &str) -> (String, String) {
    let region = region.trim();
    let region = if region.is_empty() {
        "us-east-1"
    } else {
        region
    };
    let host = format!("q.{}.amazonaws.com", region);
    (format!("https://{}/", host), host)
}

fn codewhisperer_list_available_profiles_endpoint(region: &str) -> (String, String) {
    let region = region.trim();
    let region = if region.is_empty() {
        "us-east-1"
    } else {
        region
    };
    let host = format!("codewhisperer.{}.amazonaws.com", region);
    (format!("https://{}/ListAvailableProfiles", host), host)
}

fn is_transient_profile_fetch_error(err: &anyhow::Error) -> bool {
    let msg = format!("{:#}", err);
    if msg.contains("empty profile list") {
        return false;
    }
    if msg.starts_with("HTTP ") {
        return msg.starts_with("HTTP 5") || msg.starts_with("HTTP 429");
    }
    true
}

async fn list_available_profiles_in_region(
    credentials: &KiroCredentials,
    config: &Config,
    token: &str,
    proxy: Option<&ProxyConfig>,
    region: &str,
) -> anyhow::Result<String> {
    let (url, host) = list_available_profiles_endpoint(region);
    let machine_id = machine_id::generate_from_credentials(credentials, config)
        .ok_or_else(|| anyhow::anyhow!("无法生成 machineId"))?;
    let kiro_version = &config.kiro_version;
    let user_agent = format!(
        "aws-sdk-js/1.0.0 ua/2.1 os/{} lang/js md/nodejs#{} \
         api/codewhispererruntime#1.0.0 m/N,E KiroIDE-{}-{}",
        config.system_version, config.node_version, kiro_version, machine_id
    );
    let amz_user_agent = format!(
        "{} KiroIDE-{}-{}",
        USAGE_LIMITS_AMZ_USER_AGENT_PREFIX, kiro_version, machine_id
    );
    let body = serde_json::to_string(&serde_json::json!({ "maxResults": 10 }))?;

    let client = build_client(proxy, 60, config.tls_backend)?;
    let mut request = client
        .post(&url)
        .header("Accept", "application/x-amz-json-1.0")
        .header("Content-Type", "application/x-amz-json-1.0")
        .header("x-amz-target", LIST_AVAILABLE_PROFILES_TARGET)
        .header("x-amz-user-agent", &amz_user_agent)
        .header("User-Agent", &user_agent)
        .header("host", &host)
        .header("amz-sdk-invocation-id", uuid::Uuid::new_v4().to_string())
        .header("amz-sdk-request", "attempt=1; max=1")
        .header("x-amzn-kiro-agent-mode", "vibe")
        .header("x-amzn-codewhisperer-optout", "true")
        .header("Authorization", format!("Bearer {}", token))
        .header("Connection", "close")
        .body(body);

    if credentials.is_external_idp() {
        request = request.header("TokenType", "EXTERNAL_IDP");
    }

    let response = request.send().await?;
    let status = response.status();
    let body_text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        bail!("HTTP {}: {}", status.as_u16(), body_text);
    }

    let data: ListAvailableProfilesResponse = serde_json::from_str(&body_text)?;
    data.profiles
        .into_iter()
        .map(|p| p.arn.trim().to_string())
        .find(|arn| !arn.is_empty())
        .ok_or_else(|| anyhow::anyhow!("empty profile list"))
}

async fn list_available_profiles_codewhisperer_in_region(
    credentials: &KiroCredentials,
    config: &Config,
    token: &str,
    proxy: Option<&ProxyConfig>,
    region: &str,
) -> anyhow::Result<String> {
    let (url, host) = codewhisperer_list_available_profiles_endpoint(region);
    let machine_id = machine_id::generate_from_credentials(credentials, config)
        .ok_or_else(|| anyhow::anyhow!("无法生成 machineId"))?;
    let kiro_version = &config.kiro_version;
    let user_agent = format!(
        "aws-sdk-js/1.0.0 ua/2.1 os/{} lang/js md/nodejs#{} \
         api/codewhispererruntime#1.0.0 m/N,E KiroIDE-{}-{}",
        config.system_version, config.node_version, kiro_version, machine_id
    );
    let amz_user_agent = format!(
        "{} KiroIDE-{}-{}",
        USAGE_LIMITS_AMZ_USER_AGENT_PREFIX, kiro_version, machine_id
    );

    let client = build_client(proxy, 60, config.tls_backend)?;
    let mut request = client
        .post(&url)
        .header("Accept", "application/json")
        .header("Content-Type", "application/json")
        .header("x-amz-user-agent", &amz_user_agent)
        .header("User-Agent", &user_agent)
        .header("host", &host)
        .header("amz-sdk-invocation-id", uuid::Uuid::new_v4().to_string())
        .header("amz-sdk-request", "attempt=1; max=1")
        .header("x-amzn-kiro-agent-mode", "vibe")
        .header("x-amzn-codewhisperer-optout", "true")
        .header("Authorization", format!("Bearer {}", token))
        .header("Connection", "close")
        .json(&serde_json::json!({ "maxResults": 10 }));

    if credentials.is_external_idp() {
        request = request.header("TokenType", "EXTERNAL_IDP");
    }

    let response = request.send().await?;
    let status = response.status();
    let body_text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        bail!("HTTP {}: {}", status.as_u16(), body_text);
    }

    let data: ListAvailableProfilesResponse = serde_json::from_str(&body_text)?;
    data.profiles
        .into_iter()
        .map(|p| p.arn.trim().to_string())
        .find(|arn| !arn.is_empty())
        .ok_or_else(|| anyhow::anyhow!("empty profile list"))
}

async fn list_available_profiles_with_retry_in_region(
    credentials: &KiroCredentials,
    config: &Config,
    token: &str,
    proxy: Option<&ProxyConfig>,
    region: &str,
) -> anyhow::Result<String> {
    let mut last_error = None;
    for attempt in 1..=3 {
        match list_available_profiles_in_region(credentials, config, token, proxy, region).await {
            Ok(profile_arn) => return Ok(profile_arn),
            Err(err) => {
                let transient = is_transient_profile_fetch_error(&err);
                last_error = Some(err);
                if !transient || attempt == 3 {
                    break;
                }
                tokio::time::sleep(StdDuration::from_millis(200 * attempt as u64)).await;
            }
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("profileArn 查询失败")))
}

async fn list_available_profiles_codewhisperer_with_retry_in_region(
    credentials: &KiroCredentials,
    config: &Config,
    token: &str,
    proxy: Option<&ProxyConfig>,
    region: &str,
) -> anyhow::Result<String> {
    let mut last_error = None;
    for attempt in 1..=3 {
        match list_available_profiles_codewhisperer_in_region(
            credentials,
            config,
            token,
            proxy,
            region,
        )
        .await
        {
            Ok(profile_arn) => return Ok(profile_arn),
            Err(err) => {
                let transient = is_transient_profile_fetch_error(&err);
                last_error = Some(err);
                if !transient || attempt == 3 {
                    break;
                }
                tokio::time::sleep(StdDuration::from_millis(200 * attempt as u64)).await;
            }
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("profileArn 查询失败")))
}

async fn resolve_profile_arn(
    credentials: &KiroCredentials,
    config: &Config,
    token: &str,
    proxy: Option<&ProxyConfig>,
) -> anyhow::Result<String> {
    // Builder ID（Kiro 个人号）：上游对 ListAvailableProfiles 直接回
    // `AWS Builder ID is not supported for this operation.`，探测再多区域也拿不到，
    // 直接用内置的共用 profileArn。
    if credentials.is_builder_id_identity() && !credentials.is_enterprise_identity() {
        return Ok(KiroCredentials::BUILDER_ID_PROFILE_ARN.to_string());
    }

    let region_candidates = profile_region_candidates(credentials, config);

    if credentials.is_enterprise_identity() && !credentials.is_external_idp() {
        for region in &region_candidates {
            match list_available_profiles_codewhisperer_with_retry_in_region(
                credentials,
                config,
                token,
                proxy,
                region,
            )
            .await
            {
                Ok(profile_arn) => {
                    tracing::info!(
                        "KAM Enterprise profileArn 探测命中 region={}: {}",
                        region,
                        profile_arn
                    );
                    return Ok(profile_arn);
                }
                Err(err) => {
                    tracing::debug!(
                        "CodeWhisperer ListAvailableProfiles 在 region={} 未命中: {}",
                        region,
                        err
                    );
                }
            }
        }
    }

    for region in region_candidates {
        match list_available_profiles_with_retry_in_region(
            credentials,
            config,
            token,
            proxy,
            &region,
        )
        .await
        {
            Ok(profile_arn) => {
                tracing::info!(
                    "跨区域探测 profileArn 命中 region={}: {}",
                    region,
                    profile_arn
                );
                return Ok(profile_arn);
            }
            Err(err) => {
                tracing::debug!("ListAvailableProfiles 在 region={} 未命中: {}", region, err);
            }
        }
    }

    match profile_arn_from_token_refresh(credentials, config, proxy).await {
        Ok(profile_arn) => {
            tracing::info!("刷新 Token 响应获取 profileArn: {}", profile_arn);
            return Ok(profile_arn);
        }
        Err(err) => {
            tracing::debug!("刷新 Token 响应未能提供 profileArn: {}", err);
            Err(anyhow::anyhow!("no available Kiro profile: {}", err))
        }
    }
}

fn extract_refreshed_profile_arn(credentials: &KiroCredentials) -> anyhow::Result<String> {
    credentials
        .profile_arn
        .as_deref()
        .map(str::trim)
        .filter(|profile_arn| !profile_arn.is_empty())
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("refresh response did not include profileArn"))
}

async fn profile_arn_from_token_refresh(
    credentials: &KiroCredentials,
    config: &Config,
    proxy: Option<&ProxyConfig>,
) -> anyhow::Result<String> {
    let refreshed = refresh_token(credentials, config, proxy).await?;
    extract_refreshed_profile_arn(&refreshed)
}

/// 获取使用额度信息
pub(crate) async fn get_usage_limits(
    credentials: &KiroCredentials,
    config: &Config,
    token: &str,
    proxy: Option<&ProxyConfig>,
) -> anyhow::Result<UsageLimitsResponse> {
    tracing::debug!("正在获取使用额度信息...");

    // 优先级：凭据.api_region > profileArn.region > config.api_region > config.region
    let region = credentials.effective_data_region(config);
    let host = format!("q.{}.amazonaws.com", region);
    let machine_id = machine_id::generate_from_credentials(credentials, config)
        .ok_or_else(|| anyhow::anyhow!("无法生成 machineId"))?;
    let kiro_version = &config.kiro_version;

    // 构建 URL
    let mut url = format!(
        "https://{}/getUsageLimits?origin=AI_EDITOR&resourceType=AGENTIC_REQUEST",
        host
    );

    // profileArn 是可选的
    if let Some(profile_arn) = &credentials.profile_arn {
        url.push_str(&format!("&profileArn={}", urlencoding::encode(profile_arn)));
    }

    // 构建 User-Agent headers
    let user_agent = format!(
        "aws-sdk-js/1.0.0 ua/2.1 os/darwin#24.6.0 lang/js md/nodejs#22.21.1 \
         api/codewhispererruntime#1.0.0 m/N,E KiroIDE-{}-{}",
        kiro_version, machine_id
    );
    let amz_user_agent = format!(
        "{} KiroIDE-{}-{}",
        USAGE_LIMITS_AMZ_USER_AGENT_PREFIX, kiro_version, machine_id
    );

    let client = build_client(proxy, 60, config.tls_backend)?;

    let mut request = client
        .get(&url)
        .header("x-amz-user-agent", &amz_user_agent)
        .header("User-Agent", &user_agent)
        .header("host", &host)
        .header("amz-sdk-invocation-id", uuid::Uuid::new_v4().to_string())
        .header("amz-sdk-request", "attempt=1; max=1")
        .header("Authorization", format!("Bearer {}", token))
        .header("Connection", "close");

    if credentials.is_external_idp() {
        request = request.header("TokenType", "EXTERNAL_IDP");
    }

    let response = request.send().await?;

    let status = response.status();
    if !status.is_success() {
        let body_text = response.text().await.unwrap_or_default();
        let error_msg = match status.as_u16() {
            401 => "认证失败，Token 无效或已过期",
            403 => "权限不足，无法获取使用额度",
            429 => "请求过于频繁，已被限流",
            500..=599 => "服务器错误，AWS 服务暂时不可用",
            _ => "获取使用额度失败",
        };
        bail!("{}: {} {}", error_msg, status, body_text);
    }

    let data: UsageLimitsResponse = response.json().await?;
    Ok(data)
}

fn rest_api_region_candidates(sso_region: &str) -> Vec<String> {
    let primary = if sso_region.trim().is_empty() {
        "us-east-1"
    } else {
        sso_region.trim()
    };
    let mut regions = vec![primary.to_string()];
    for fallback in ["us-east-1", "eu-central-1"] {
        if !regions.iter().any(|region| region == fallback) {
            regions.push(fallback.to_string());
        }
    }
    regions
}

/// 设置用户偏好（用于开启/关闭 overage）。
pub(crate) async fn set_user_preference(
    credentials: &KiroCredentials,
    config: &Config,
    token: &str,
    proxy: Option<&ProxyConfig>,
    overage_status: &str,
) -> anyhow::Result<()> {
    if overage_status != "ENABLED" && overage_status != "DISABLED" {
        anyhow::bail!("overageStatus 必须是 ENABLED 或 DISABLED");
    }

    let machine_id = machine_id::generate_from_credentials(credentials, config)
        .ok_or_else(|| anyhow::anyhow!("无法生成 machineId"))?;
    let kiro_version = &config.kiro_version;
    let user_agent = format!(
        "aws-sdk-js/1.0.0 ua/2.1 os/{} lang/js md/nodejs#{} api/codewhispererruntime#1.0.0 m/N,E KiroIDE-{}-{}",
        config.system_version, config.node_version, kiro_version, machine_id
    );
    let amz_user_agent = format!(
        "{} KiroIDE-{}-{}",
        USAGE_LIMITS_AMZ_USER_AGENT_PREFIX, kiro_version, machine_id
    );

    let client = build_client(proxy, 60, config.tls_backend)?;
    let body = if let Some(profile_arn) = credentials.profile_arn.as_deref() {
        serde_json::json!({
            "overageConfiguration": { "overageStatus": overage_status },
            "profileArn": profile_arn,
        })
    } else {
        serde_json::json!({
            "overageConfiguration": { "overageStatus": overage_status },
        })
    };

    let mut last_error = None;
    for (idx, region) in rest_api_region_candidates(credentials.effective_auth_region(config))
        .iter()
        .enumerate()
    {
        let host = format!("q.{}.amazonaws.com", region);
        let url = format!("https://{}/setUserPreference", host);
        let mut request = client
            .post(&url)
            .header("x-amz-user-agent", &amz_user_agent)
            .header("User-Agent", &user_agent)
            .header("host", &host)
            .header("amz-sdk-invocation-id", uuid::Uuid::new_v4().to_string())
            .header("amz-sdk-request", "attempt=1; max=1")
            .header("Authorization", format!("Bearer {}", token))
            .header("content-type", "application/json")
            .header("Connection", "close")
            .json(&body);

        if credentials.is_external_idp() {
            request = request.header("TokenType", "EXTERNAL_IDP");
        }

        let response = request.send().await?;
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }

        let body_text = response.text().await.unwrap_or_default();
        if status.as_u16() == 403
            && idx + 1 < rest_api_region_candidates(credentials.effective_auth_region(config)).len()
        {
            last_error = Some(format!("{} {}", status, body_text));
            continue;
        }

        let error_msg = match status.as_u16() {
            400 => "请求参数错误，账号可能不支持超额",
            401 => "认证失败，Token 无效或已过期",
            403 => "权限不足，无法设置用户偏好",
            429 => "请求过于频繁，已被限流",
            500..=599 => "服务器错误，AWS 服务暂时不可用",
            _ => "设置用户偏好失败",
        };
        bail!("{}: {} {}", error_msg, status, body_text);
    }

    bail!(
        "权限不足，无法设置用户偏好: {}",
        last_error.unwrap_or_else(|| "无可用端点".to_string())
    )
}

// ============================================================================
// 多凭据 Token 管理器
// ============================================================================

/// 单个凭据条目的状态
struct CredentialEntry {
    /// 凭据唯一 ID
    id: u64,
    /// 凭据信息
    credentials: KiroCredentials,
    /// API 调用连续失败次数
    failure_count: u32,
    /// 是否已禁用
    disabled: bool,
    /// 禁用原因（用于区分手动禁用 vs 自动禁用，便于自愈）
    disabled_reason: Option<DisabledReason>,
    /// API 调用成功次数
    success_count: u64,
    /// 最后一次 API 调用时间（RFC3339 格式）
    last_used_at: Option<String>,
}

/// 禁用原因
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DisabledReason {
    /// Admin API 手动禁用
    Manual,
    /// 连续失败达到阈值后自动禁用
    TooManyFailures,
    /// 额度已用尽（如 MONTHLY_REQUEST_COUNT）
    QuotaExceeded,
}

/// 统计数据持久化条目
#[derive(Serialize, Deserialize)]
struct StatsEntry {
    success_count: u64,
    last_used_at: Option<String>,
}

// ============================================================================
// Admin API 公开结构
// ============================================================================

/// 凭据条目快照（用于 Admin API 读取）
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CredentialEntrySnapshot {
    /// 凭据唯一 ID
    pub id: u64,
    /// 优先级
    pub priority: u32,
    /// 是否被禁用
    pub disabled: bool,
    /// 连续失败次数
    pub failure_count: u32,
    /// 认证方式
    pub auth_method: Option<String>,
    /// 是否有 Profile ARN
    pub has_profile_arn: bool,
    /// Token 过期时间
    pub expires_at: Option<String>,
    /// refreshToken 的 SHA-256 哈希（用于前端重复检测）
    pub refresh_token_hash: Option<String>,
    /// 用户邮箱（用于前端显示）
    pub email: Option<String>,
    /// API 调用成功次数
    pub success_count: u64,
    /// 最后一次 API 调用时间（RFC3339 格式）
    pub last_used_at: Option<String>,
    /// 是否配置了凭据级代理
    pub has_proxy: bool,
    /// 代理 URL（用于前端展示）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy_url: Option<String>,
    /// 账号来源分类
    pub account_source: Option<String>,
    /// 账号来源展示标签
    pub account_source_label: Option<String>,
    /// KAM 顶层 idp 原始值
    pub kam_idp: Option<String>,
    /// KAM credentials.provider 原始值
    pub kam_provider: Option<String>,
    /// KAM 分组 ID
    pub kam_group_id: Option<String>,
    /// KAM 分组名称
    pub kam_group_name: Option<String>,
    /// KAM / 手动标签
    pub labels: Vec<String>,
    /// 最近一次显式 Token 刷新时间
    pub last_token_refresh_at: Option<String>,
    /// 最近一次存活检测时间
    pub last_liveness_check_at: Option<String>,
}

/// 凭据管理器状态快照
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagerSnapshot {
    /// 凭据条目列表
    pub entries: Vec<CredentialEntrySnapshot>,
    /// 当前活跃凭据 ID
    pub current_id: u64,
    /// 总凭据数量
    pub total: usize,
    /// 可用凭据数量
    pub available: usize,
}

/// 多凭据 Token 管理器
///
/// 支持多个凭据的管理，实现固定优先级 + 故障转移策略
/// 故障统计基于 API 调用结果，而非 Token 刷新结果
pub struct MultiTokenManager {
    config: Config,
    proxy: Option<ProxyConfig>,
    /// 凭据条目列表
    entries: Mutex<Vec<CredentialEntry>>,
    /// 当前活动凭据 ID
    current_id: Mutex<u64>,
    /// Token 刷新锁，确保同一时间只有一个刷新操作
    refresh_lock: TokioMutex<()>,
    /// 凭据文件路径（用于回写）
    credentials_path: Option<PathBuf>,
    /// 是否为多凭据格式（数组格式才回写）
    is_multiple_format: AtomicBool,
    /// 负载均衡模式（运行时可修改）
    load_balancing_mode: Mutex<String>,
    /// 最近一次统计持久化时间（用于 debounce）
    last_stats_save_at: Mutex<Option<Instant>>,
    /// 统计数据是否有未落盘更新
    stats_dirty: AtomicBool,
    /// Round-Robin 计数器（balanced 模式下用于均匀轮转凭据）
    rr_counter: AtomicU64,
    /// 缓存模拟开关
    cache_simulation_enabled: Mutex<bool>,
    /// 缓存读取比例
    cache_read_ratio: Mutex<f64>,
    /// 缓存写入比例
    cache_creation_ratio: Mutex<f64>,
    /// 凭据事件日志存储
    event_store: Mutex<Option<Arc<CredentialEventStore>>>,
}

/// 每个凭据最大 API 调用失败次数
const MAX_FAILURES_PER_CREDENTIAL: u32 = 3;
/// 统计数据持久化防抖间隔
const STATS_SAVE_DEBOUNCE: StdDuration = StdDuration::from_secs(30);

/// API 调用上下文
///
/// 绑定特定凭据的调用上下文，确保 token、credentials 和 id 的一致性
/// 用于解决并发调用时 current_id 竞态问题
#[derive(Clone)]
pub struct CallContext {
    /// 凭据 ID（用于 report_success/report_failure）
    pub id: u64,
    /// 凭据信息（用于构建请求头）
    pub credentials: KiroCredentials,
    /// 访问 Token
    pub token: String,
}

impl MultiTokenManager {
    /// 创建多凭据 Token 管理器
    ///
    /// # Arguments
    /// * `config` - 应用配置
    /// * `credentials` - 凭据列表
    /// * `proxy` - 可选的代理配置
    /// * `credentials_path` - 凭据文件路径（用于回写）
    /// * `is_multiple_format` - 是否为多凭据格式（数组格式才回写）
    pub fn new(
        config: Config,
        credentials: Vec<KiroCredentials>,
        proxy: Option<ProxyConfig>,
        credentials_path: Option<PathBuf>,
        is_multiple_format: bool,
    ) -> anyhow::Result<Self> {
        // 计算当前最大 ID，为没有 ID 的凭据分配新 ID
        let max_existing_id = credentials.iter().filter_map(|c| c.id).max().unwrap_or(0);
        let mut next_id = max_existing_id + 1;
        let mut has_new_ids = false;
        let mut has_new_machine_ids = false;
        let config_ref = &config;

        let entries: Vec<CredentialEntry> = credentials
            .into_iter()
            .map(|mut cred| {
                cred.canonicalize_auth_method();
                let id = cred.id.unwrap_or_else(|| {
                    let id = next_id;
                    next_id += 1;
                    cred.id = Some(id);
                    has_new_ids = true;
                    id
                });
                if cred.machine_id.is_none() {
                    if let Some(machine_id) =
                        machine_id::generate_from_credentials(&cred, config_ref)
                    {
                        cred.machine_id = Some(machine_id);
                        has_new_machine_ids = true;
                    }
                }
                CredentialEntry {
                    id,
                    credentials: cred.clone(),
                    failure_count: 0,
                    disabled: cred.disabled, // 从配置文件读取 disabled 状态
                    disabled_reason: if cred.disabled {
                        Some(DisabledReason::Manual)
                    } else {
                        None
                    },
                    success_count: 0,
                    last_used_at: None,
                }
            })
            .collect();

        // 检测重复 ID
        let mut seen_ids = std::collections::HashSet::new();
        let mut duplicate_ids = Vec::new();
        for entry in &entries {
            if !seen_ids.insert(entry.id) {
                duplicate_ids.push(entry.id);
            }
        }
        if !duplicate_ids.is_empty() {
            anyhow::bail!("检测到重复的凭据 ID: {:?}", duplicate_ids);
        }

        // 选择初始凭据：优先级最高（priority 最小）的凭据，无凭据时为 0
        let initial_id = entries
            .iter()
            .min_by_key(|e| e.credentials.priority)
            .map(|e| e.id)
            .unwrap_or(0);

        let load_balancing_mode = config.load_balancing_mode.clone();
        let cache_simulation_enabled = config.cache_simulation_enabled;
        let cache_read_ratio = config.cache_read_ratio;
        let cache_creation_ratio = config.cache_creation_ratio;
        let manager = Self {
            config,
            proxy,
            entries: Mutex::new(entries),
            current_id: Mutex::new(initial_id),
            refresh_lock: TokioMutex::new(()),
            credentials_path,
            is_multiple_format: AtomicBool::new(is_multiple_format),
            load_balancing_mode: Mutex::new(load_balancing_mode),
            last_stats_save_at: Mutex::new(None),
            stats_dirty: AtomicBool::new(false),
            rr_counter: AtomicU64::new(0),
            cache_simulation_enabled: Mutex::new(cache_simulation_enabled),
            cache_read_ratio: Mutex::new(cache_read_ratio),
            cache_creation_ratio: Mutex::new(cache_creation_ratio),
            event_store: Mutex::new(None),
        };

        // 如果有新分配的 ID 或新生成的 machineId，立即持久化到配置文件
        if has_new_ids || has_new_machine_ids {
            if let Err(e) = manager.persist_credentials() {
                tracing::warn!("补全凭据 ID/machineId 后持久化失败: {}", e);
            } else {
                tracing::info!("已补全凭据 ID/machineId 并写回配置文件");
            }
        }

        // 加载持久化的统计数据（success_count, last_used_at）
        manager.load_stats();

        Ok(manager)
    }

    /// 获取配置的引用
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// 设置凭据事件日志存储
    pub fn set_event_store(&self, store: Arc<CredentialEventStore>) {
        *self.event_store.lock() = Some(store);
    }

    fn emit_event(&self, event: CredentialEvent) {
        if let Some(ref store) = *self.event_store.lock() {
            store.push(event);
        }
    }

    /// 获取当前活动凭据的克隆
    pub fn credentials(&self) -> KiroCredentials {
        let entries = self.entries.lock();
        let current_id = *self.current_id.lock();
        entries
            .iter()
            .find(|e| e.id == current_id)
            .map(|e| e.credentials.clone())
            .unwrap_or_default()
    }

    /// 获取凭据总数
    pub fn total_count(&self) -> usize {
        self.entries.lock().len()
    }

    /// 获取可用凭据数量
    pub fn available_count(&self) -> usize {
        self.entries.lock().iter().filter(|e| !e.disabled).count()
    }

    /// 根据负载均衡模式选择下一个凭据
    ///
    /// - priority 模式：选择优先级最高（priority 最小）的可用凭据
    /// - balanced 模式：轮询选择可用凭据
    ///
    /// # 参数
    /// - `model`: 可选的模型名称，用于过滤支持该模型的凭据（如 opus 模型需要付费订阅）
    fn select_next_credential(&self, model: Option<&str>) -> Option<(u64, KiroCredentials)> {
        let entries = self.entries.lock();

        // 检查是否是 opus 模型
        let is_opus = model
            .map(|m| m.to_lowercase().contains("opus"))
            .unwrap_or(false);

        // 过滤可用凭据
        let available: Vec<_> = entries
            .iter()
            .filter(|e| {
                if e.disabled {
                    return false;
                }
                // 如果是 opus 模型，需要检查订阅等级
                if is_opus && !e.credentials.supports_opus() {
                    return false;
                }
                true
            })
            .collect();

        if available.is_empty() {
            return None;
        }

        let mode = self.load_balancing_mode.lock().clone();
        let mode = mode.as_str();

        match mode {
            "balanced" => {
                // Round-Robin 策略：均匀轮转所有可用凭据
                let idx = self.rr_counter.fetch_add(1, Ordering::Relaxed) as usize;
                let entry = &available[idx % available.len()];

                Some((entry.id, entry.credentials.clone()))
            }
            _ => {
                // priority 模式（默认）：选择优先级最高的
                let entry = available.iter().min_by_key(|e| e.credentials.priority)?;
                Some((entry.id, entry.credentials.clone()))
            }
        }
    }

    /// 获取 API 调用上下文
    ///
    /// 返回绑定了 id、credentials 和 token 的调用上下文
    /// 确保整个 API 调用过程中使用一致的凭据信息
    ///
    /// 如果 Token 过期或即将过期，会自动刷新
    /// Token 刷新失败时会尝试下一个可用凭据（不计入失败次数）
    ///
    /// # 参数
    /// - `model`: 可选的模型名称，用于过滤支持该模型的凭据（如 opus 模型需要付费订阅）
    pub async fn acquire_context(&self, model: Option<&str>) -> anyhow::Result<CallContext> {
        let total = self.total_count();
        let mut tried_count = 0;

        loop {
            if tried_count >= total {
                anyhow::bail!(
                    "所有凭据均无法获取有效 Token（可用: {}/{}）",
                    self.available_count(),
                    total
                );
            }

            let (id, credentials) = {
                let is_balanced = self.load_balancing_mode.lock().as_str() == "balanced";

                // balanced 模式：每次请求都轮询选择，不固定 current_id
                // priority 模式：优先使用 current_id 指向的凭据
                let current_hit = if is_balanced {
                    None
                } else {
                    let entries = self.entries.lock();
                    let current_id = *self.current_id.lock();
                    entries
                        .iter()
                        .find(|e| e.id == current_id && !e.disabled)
                        .map(|e| (e.id, e.credentials.clone()))
                };

                if let Some(hit) = current_hit {
                    hit
                } else {
                    // 当前凭据不可用或 balanced 模式，根据负载均衡策略选择
                    let mut best = self.select_next_credential(model);

                    // 没有可用凭据：如果是"自动禁用导致全灭"，做一次类似重启的自愈
                    if best.is_none() {
                        let mut entries = self.entries.lock();
                        if entries.iter().any(|e| {
                            e.disabled && e.disabled_reason == Some(DisabledReason::TooManyFailures)
                        }) {
                            tracing::warn!(
                                "所有凭据均已被自动禁用，执行自愈：重置失败计数并重新启用（等价于重启）"
                            );
                            for e in entries.iter_mut() {
                                if e.disabled_reason == Some(DisabledReason::TooManyFailures) {
                                    e.disabled = false;
                                    e.disabled_reason = None;
                                    e.failure_count = 0;
                                }
                            }
                            drop(entries);
                            best = self.select_next_credential(model);
                        }
                    }

                    if let Some((new_id, new_creds)) = best {
                        // 更新 current_id
                        let mut current_id = self.current_id.lock();
                        *current_id = new_id;
                        (new_id, new_creds)
                    } else {
                        let entries = self.entries.lock();
                        // 注意：必须在 bail! 之前计算 available_count，
                        // 因为 available_count() 会尝试获取 entries 锁，
                        // 而此时我们已经持有该锁，会导致死锁
                        let available = entries.iter().filter(|e| !e.disabled).count();
                        anyhow::bail!("所有凭据均已禁用（{}/{}）", available, total);
                    }
                }
            };

            // 尝试获取/刷新 Token
            match self.try_ensure_token(id, &credentials).await {
                Ok(ctx) => {
                    return Ok(ctx);
                }
                Err(e) => {
                    tracing::warn!("凭据 #{} Token 刷新失败，尝试下一个凭据: {}", id, e);

                    // Token 刷新失败，切换到下一个优先级的凭据（不计入失败次数）
                    self.switch_to_next_by_priority();
                    tried_count += 1;
                }
            }
        }
    }

    /// 切换到下一个优先级最高的可用凭据（内部方法）
    fn switch_to_next_by_priority(&self) {
        let entries = self.entries.lock();
        let mut current_id = self.current_id.lock();

        // 选择优先级最高的未禁用凭据（排除当前凭据）
        if let Some(entry) = entries
            .iter()
            .filter(|e| !e.disabled && e.id != *current_id)
            .min_by_key(|e| e.credentials.priority)
        {
            *current_id = entry.id;
            tracing::info!(
                "已切换到凭据 #{}（优先级 {}）",
                entry.id,
                entry.credentials.priority
            );
        }
    }

    /// 选择优先级最高的未禁用凭据作为当前凭据（内部方法）
    ///
    /// 与 `switch_to_next_by_priority` 不同，此方法不排除当前凭据，
    /// 纯粹按优先级选择，用于优先级变更后立即生效
    fn select_highest_priority(&self) {
        let entries = self.entries.lock();
        let mut current_id = self.current_id.lock();

        // 选择优先级最高的未禁用凭据（不排除当前凭据）
        if let Some(best) = entries
            .iter()
            .filter(|e| !e.disabled)
            .min_by_key(|e| e.credentials.priority)
        {
            if best.id != *current_id {
                tracing::info!(
                    "优先级变更后切换凭据: #{} -> #{}（优先级 {}）",
                    *current_id,
                    best.id,
                    best.credentials.priority
                );
                *current_id = best.id;
            }
        }
    }

    /// 企业身份登录不会总是在刷新响应里返回 profileArn，需要首次使用时通过
    /// ListAvailableProfiles 拉取并写回凭据文件。
    async fn ensure_profile_arn(
        &self,
        id: u64,
        credentials: KiroCredentials,
        token: &str,
    ) -> anyhow::Result<KiroCredentials> {
        if !credentials.needs_profile_arn_resolution() {
            return Ok(credentials);
        }

        if let Some(current) = {
            let entries = self.entries.lock();
            entries
                .iter()
                .find(|e| e.id == id)
                .map(|e| e.credentials.clone())
        } {
            if current.profile_arn.is_some() {
                return Ok(current);
            }
        }

        let effective_proxy = credentials.effective_proxy(self.proxy.as_ref());
        let profile_arn =
            match resolve_profile_arn(&credentials, &self.config, token, effective_proxy.as_ref())
                .await
            {
                Ok(profile_arn) => profile_arn,
                Err(err) if !credentials.is_external_idp() => {
                    tracing::warn!(
                        "Enterprise 凭据 #{} 未能自动获取 profileArn，将继续使用原凭据: {}",
                        id,
                        err
                    );
                    return Ok(credentials);
                }
                Err(err) => return Err(err),
            };

        let mut updated = credentials;
        updated.profile_arn = Some(profile_arn.clone());

        {
            let mut entries = self.entries.lock();
            if let Some(entry) = entries.iter_mut().find(|e| e.id == id) {
                entry.credentials.profile_arn = Some(profile_arn.clone());
            }
        }

        if let Err(e) = self.persist_credentials() {
            tracing::warn!("凭据自动获取 profileArn 后持久化失败: {}", e);
        }

        tracing::info!("凭据 #{} 自动获取 profileArn: {}", id, profile_arn);
        Ok(updated)
    }

    /// 尝试使用指定凭据获取有效 Token
    ///
    /// 使用双重检查锁定模式，确保同一时间只有一个刷新操作
    ///
    /// # Arguments
    /// * `id` - 凭据 ID，用于更新正确的条目
    /// * `credentials` - 凭据信息
    async fn try_ensure_token(
        &self,
        id: u64,
        credentials: &KiroCredentials,
    ) -> anyhow::Result<CallContext> {
        // API Key 凭据：无过期、无刷新，直接返回
        if credentials.is_api_key() {
            let token = credentials
                .access_token
                .clone()
                .ok_or_else(|| anyhow::anyhow!("API Key 凭据 #{} 缺少 access_token", id))?;
            if token.trim().is_empty() {
                anyhow::bail!("API Key 凭据 #{} 的 access_token 为空", id);
            }
            return Ok(CallContext {
                id,
                credentials: credentials.clone(),
                token,
            });
        }

        // 第一次检查（无锁）：快速判断是否需要刷新
        let needs_refresh = is_token_expired(credentials) || is_token_expiring_soon(credentials);

        let creds = if needs_refresh {
            // 获取刷新锁，确保同一时间只有一个刷新操作
            let _guard = self.refresh_lock.lock().await;

            // 第二次检查：获取锁后重新读取凭据，因为其他请求可能已经完成刷新
            let current_creds = {
                let entries = self.entries.lock();
                entries
                    .iter()
                    .find(|e| e.id == id)
                    .map(|e| e.credentials.clone())
                    .ok_or_else(|| anyhow::anyhow!("凭据 #{} 不存在", id))?
            };

            if is_token_expired(&current_creds) || is_token_expiring_soon(&current_creds) {
                // 确实需要刷新
                let effective_proxy = current_creds.effective_proxy(self.proxy.as_ref());
                let new_creds =
                    match refresh_token(&current_creds, &self.config, effective_proxy.as_ref())
                        .await
                    {
                        Ok(new_creds) => {
                            self.emit_event(
                                CredentialEvent::new(CredentialEventType::TokenRefreshSuccess, id)
                                    .with_reason("Token 自动刷新成功"),
                            );
                            new_creds
                        }
                        Err(e) => {
                            self.emit_event(
                                CredentialEvent::new(CredentialEventType::TokenRefreshFailure, id)
                                    .with_reason(format!("Token 自动刷新失败: {}", e)),
                            );
                            return Err(e);
                        }
                    };

                if is_token_expired(&new_creds) {
                    anyhow::bail!("刷新后的 Token 仍然无效或已过期");
                }

                // 更新凭据
                {
                    let mut entries = self.entries.lock();
                    if let Some(entry) = entries.iter_mut().find(|e| e.id == id) {
                        entry.credentials = new_creds.clone();
                    }
                }

                // 回写凭据到文件（仅多凭据格式），失败只记录警告
                if let Err(e) = self.persist_credentials() {
                    tracing::warn!("Token 刷新后持久化失败（不影响本次请求）: {}", e);
                }

                new_creds
            } else {
                // 其他请求已经完成刷新，直接使用新凭据
                tracing::debug!("Token 已被其他请求刷新，跳过刷新");
                current_creds
            }
        } else {
            credentials.clone()
        };

        let token = creds
            .access_token
            .clone()
            .ok_or_else(|| anyhow::anyhow!("没有可用的 accessToken"))?;
        let creds = self.ensure_profile_arn(id, creds, &token).await?;

        Ok(CallContext {
            id,
            credentials: creds,
            token,
        })
    }

    /// 将凭据列表回写到源文件
    ///
    /// 仅在以下条件满足时回写：
    /// - 源文件是多凭据格式（数组）
    /// - credentials_path 已设置
    ///
    /// # Returns
    /// - `Ok(true)` - 成功写入文件
    /// - `Ok(false)` - 跳过写入（非多凭据格式或无路径配置）
    /// - `Err(_)` - 写入失败
    fn persist_credentials(&self) -> anyhow::Result<bool> {
        use anyhow::Context;

        // 仅多凭据格式才回写
        if !self.is_multiple_format.load(Ordering::Relaxed) {
            return Ok(false);
        }

        let path = match &self.credentials_path {
            Some(p) => p,
            None => return Ok(false),
        };

        // 收集所有凭据
        let credentials: Vec<KiroCredentials> = {
            let entries = self.entries.lock();
            entries
                .iter()
                .map(|e| {
                    let mut cred = e.credentials.clone();
                    cred.canonicalize_auth_method();
                    // 同步 disabled 状态到凭据对象
                    cred.disabled = e.disabled;
                    cred
                })
                .collect()
        };

        // 序列化为 pretty JSON
        let json = serde_json::to_string_pretty(&credentials).context("序列化凭据失败")?;

        // 写入文件并 fsync 确保数据落盘（容器环境持久化卷必须 fsync，否则重启后数据丢失）
        let write_result = {
            let path = path.clone();
            let json = json.clone();
            let do_write = move || -> std::io::Result<()> {
                use std::io::Write;
                let mut file = std::fs::File::create(&path)?;
                file.write_all(json.as_bytes())?;
                file.sync_all()?;
                Ok(())
            };
            if tokio::runtime::Handle::try_current().is_ok() {
                tokio::task::block_in_place(do_write)
            } else {
                do_write()
            }
        };

        if let Err(e) = write_result {
            let detail = format!(
                "回写凭据文件失败: path={:?}, credentials_count={}, json_bytes={}, os_error={:?}",
                path,
                credentials.len(),
                json.len(),
                e
            );
            tracing::error!("{}", detail);
            anyhow::bail!(detail);
        }

        tracing::debug!("已回写凭据到文件（已 fsync）: {:?}", path);
        Ok(true)
    }

    /// 获取缓存目录（凭据文件所在目录）
    pub fn cache_dir(&self) -> Option<PathBuf> {
        self.credentials_path
            .as_ref()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
    }

    /// 统计数据文件路径
    fn stats_path(&self) -> Option<PathBuf> {
        self.cache_dir().map(|d| d.join("kiro_stats.json"))
    }

    /// 从磁盘加载统计数据并应用到当前条目
    fn load_stats(&self) {
        let path = match self.stats_path() {
            Some(p) => p,
            None => return,
        };

        let content = match std::fs::read_to_string(&path) {
            Ok(c) => c,
            Err(_) => return, // 首次运行时文件不存在
        };

        let stats: HashMap<String, StatsEntry> = match serde_json::from_str(&content) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("解析统计缓存失败，将忽略: {}", e);
                return;
            }
        };

        let mut entries = self.entries.lock();
        for entry in entries.iter_mut() {
            if let Some(s) = stats.get(&entry.id.to_string()) {
                entry.success_count = s.success_count;
                entry.last_used_at = s.last_used_at.clone();
            }
        }
        *self.last_stats_save_at.lock() = Some(Instant::now());
        self.stats_dirty.store(false, Ordering::Relaxed);
        tracing::info!("已从缓存加载 {} 条统计数据", stats.len());
    }

    /// 将当前统计数据持久化到磁盘
    fn save_stats(&self) {
        let path = match self.stats_path() {
            Some(p) => p,
            None => return,
        };

        let stats: HashMap<String, StatsEntry> = {
            let entries = self.entries.lock();
            entries
                .iter()
                .map(|e| {
                    (
                        e.id.to_string(),
                        StatsEntry {
                            success_count: e.success_count,
                            last_used_at: e.last_used_at.clone(),
                        },
                    )
                })
                .collect()
        };

        match serde_json::to_string_pretty(&stats) {
            Ok(json) => {
                if let Err(e) = std::fs::write(&path, json) {
                    tracing::warn!("保存统计缓存失败: {}", e);
                } else {
                    *self.last_stats_save_at.lock() = Some(Instant::now());
                    self.stats_dirty.store(false, Ordering::Relaxed);
                }
            }
            Err(e) => tracing::warn!("序列化统计数据失败: {}", e),
        }
    }

    /// 标记统计数据已更新，并按 debounce 策略决定是否立即落盘
    fn save_stats_debounced(&self) {
        self.stats_dirty.store(true, Ordering::Relaxed);

        let should_flush = {
            let last = *self.last_stats_save_at.lock();
            match last {
                Some(last_saved_at) => last_saved_at.elapsed() >= STATS_SAVE_DEBOUNCE,
                None => true,
            }
        };

        if should_flush {
            self.save_stats();
        }
    }

    /// 报告指定凭据 API 调用成功
    ///
    /// 重置该凭据的失败计数
    ///
    /// # Arguments
    /// * `id` - 凭据 ID（来自 CallContext）
    pub fn report_success(&self, id: u64) {
        {
            let mut entries = self.entries.lock();
            if let Some(entry) = entries.iter_mut().find(|e| e.id == id) {
                entry.failure_count = 0;
                entry.success_count += 1;
                entry.last_used_at = Some(Utc::now().to_rfc3339());
                tracing::debug!(
                    "凭据 #{} API 调用成功（累计 {} 次）",
                    id,
                    entry.success_count
                );
            }
        }
        self.save_stats_debounced();
    }

    /// 报告指定凭据 API 调用失败
    ///
    /// 增加失败计数，达到阈值时禁用凭据并切换到优先级最高的可用凭据
    /// 返回是否还有可用凭据可以重试
    ///
    /// # Arguments
    /// * `id` - 凭据 ID（来自 CallContext）
    pub fn report_failure(&self, id: u64) -> bool {
        let mut auto_disabled = false;
        let result = {
            let mut entries = self.entries.lock();
            let mut current_id = self.current_id.lock();

            let entry = match entries.iter_mut().find(|e| e.id == id) {
                Some(e) => e,
                None => return entries.iter().any(|e| !e.disabled),
            };

            entry.failure_count += 1;
            entry.last_used_at = Some(Utc::now().to_rfc3339());
            let failure_count = entry.failure_count;

            tracing::warn!(
                "凭据 #{} API 调用失败（{}/{}）",
                id,
                failure_count,
                MAX_FAILURES_PER_CREDENTIAL
            );

            if failure_count >= MAX_FAILURES_PER_CREDENTIAL {
                entry.disabled = true;
                entry.disabled_reason = Some(DisabledReason::TooManyFailures);
                auto_disabled = true;
                tracing::error!("凭据 #{} 已连续失败 {} 次，已被禁用", id, failure_count);

                // 切换到优先级最高的可用凭据
                if let Some(next) = entries
                    .iter()
                    .filter(|e| !e.disabled)
                    .min_by_key(|e| e.credentials.priority)
                {
                    *current_id = next.id;
                    tracing::info!(
                        "已切换到凭据 #{}（优先级 {}）",
                        next.id,
                        next.credentials.priority
                    );
                } else {
                    tracing::error!("所有凭据均已禁用！");
                }
            }

            entries.iter().any(|e| !e.disabled)
        };
        if auto_disabled {
            self.emit_event(
                CredentialEvent::new(CredentialEventType::AutoDisabled, id).with_reason(format!(
                    "连续失败 {} 次，自动禁用",
                    MAX_FAILURES_PER_CREDENTIAL
                )),
            );
        }
        self.save_stats_debounced();
        result
    }

    /// 报告指定凭据额度已用尽
    ///
    /// 用于处理 402 Payment Required 且 reason 为 `MONTHLY_REQUEST_COUNT` 的场景：
    /// - 立即禁用该凭据（不等待连续失败阈值）
    /// - 切换到下一个可用凭据继续重试
    /// - 返回是否还有可用凭据
    pub fn report_quota_exhausted(&self, id: u64) -> bool {
        let result = {
            let mut entries = self.entries.lock();
            let mut current_id = self.current_id.lock();

            let entry = match entries.iter_mut().find(|e| e.id == id) {
                Some(e) => e,
                None => return entries.iter().any(|e| !e.disabled),
            };

            if entry.disabled {
                return entries.iter().any(|e| !e.disabled);
            }

            entry.disabled = true;
            entry.disabled_reason = Some(DisabledReason::QuotaExceeded);
            entry.last_used_at = Some(Utc::now().to_rfc3339());
            // 设为阈值，便于在管理面板中直观看到该凭据已不可用
            entry.failure_count = MAX_FAILURES_PER_CREDENTIAL;

            tracing::error!("凭据 #{} 额度已用尽（MONTHLY_REQUEST_COUNT），已被禁用", id);

            // 切换到优先级最高的可用凭据
            if let Some(next) = entries
                .iter()
                .filter(|e| !e.disabled)
                .min_by_key(|e| e.credentials.priority)
            {
                *current_id = next.id;
                tracing::info!(
                    "已切换到凭据 #{}（优先级 {}）",
                    next.id,
                    next.credentials.priority
                );
                true
            } else {
                tracing::error!("所有凭据均已禁用！");
                false
            }
        };
        self.emit_event(
            CredentialEvent::new(CredentialEventType::AutoDisabled, id).with_reason("额度用尽"),
        );
        self.save_stats_debounced();
        result
    }

    /// 切换到优先级最高的可用凭据
    ///
    /// 返回是否成功切换
    pub fn switch_to_next(&self) -> bool {
        let entries = self.entries.lock();
        let mut current_id = self.current_id.lock();

        // 选择优先级最高的未禁用凭据（排除当前凭据）
        if let Some(next) = entries
            .iter()
            .filter(|e| !e.disabled && e.id != *current_id)
            .min_by_key(|e| e.credentials.priority)
        {
            *current_id = next.id;
            tracing::info!(
                "已切换到凭据 #{}（优先级 {}）",
                next.id,
                next.credentials.priority
            );
            true
        } else {
            // 没有其他可用凭据，检查当前凭据是否可用
            entries.iter().any(|e| e.id == *current_id && !e.disabled)
        }
    }

    /// 获取使用额度信息
    pub async fn get_usage_limits(&self) -> anyhow::Result<UsageLimitsResponse> {
        let ctx = self.acquire_context(None).await?;
        let effective_proxy = ctx.credentials.effective_proxy(self.proxy.as_ref());
        get_usage_limits(
            &ctx.credentials,
            &self.config,
            &ctx.token,
            effective_proxy.as_ref(),
        )
        .await
    }

    // ========================================================================
    // Admin API 方法
    // ========================================================================

    /// 获取管理器状态快照（用于 Admin API）
    pub fn snapshot(&self) -> ManagerSnapshot {
        let entries = self.entries.lock();
        let current_id = *self.current_id.lock();
        let available = entries.iter().filter(|e| !e.disabled).count();

        ManagerSnapshot {
            entries: entries
                .iter()
                .map(|e| CredentialEntrySnapshot {
                    id: e.id,
                    priority: e.credentials.priority,
                    disabled: e.disabled,
                    failure_count: e.failure_count,
                    auth_method: e.credentials.auth_method.as_deref().map(|m| {
                        if m.eq_ignore_ascii_case("builder-id") || m.eq_ignore_ascii_case("iam") {
                            "idc".to_string()
                        } else {
                            m.to_string()
                        }
                    }),
                    has_profile_arn: e.credentials.profile_arn.is_some(),
                    expires_at: e.credentials.expires_at.clone(),
                    refresh_token_hash: if e.credentials.is_api_key() {
                        e.credentials.access_token.as_deref().map(sha256_hex)
                    } else {
                        e.credentials.refresh_token.as_deref().map(sha256_hex)
                    },
                    email: e.credentials.email.clone(),
                    success_count: e.success_count,
                    last_used_at: e.last_used_at.clone(),
                    has_proxy: e.credentials.proxy_url.is_some(),
                    proxy_url: e.credentials.proxy_url.clone(),
                    account_source: e.credentials.account_source.clone(),
                    account_source_label: e.credentials.account_source_label.clone(),
                    kam_idp: e.credentials.kam_idp.clone(),
                    kam_provider: e.credentials.kam_provider.clone(),
                    kam_group_id: e.credentials.kam_group_id.clone(),
                    kam_group_name: e.credentials.kam_group_name.clone(),
                    labels: e.credentials.labels.clone(),
                    last_token_refresh_at: e.credentials.last_token_refresh_at.clone(),
                    last_liveness_check_at: e.credentials.last_liveness_check_at.clone(),
                })
                .collect(),
            current_id,
            total: entries.len(),
            available,
        }
    }

    /// 设置凭据禁用状态（Admin API）
    pub fn set_disabled(&self, id: u64, disabled: bool) -> anyhow::Result<()> {
        {
            let mut entries = self.entries.lock();
            let entry = entries
                .iter_mut()
                .find(|e| e.id == id)
                .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?;
            entry.disabled = disabled;
            if !disabled {
                // 启用时重置失败计数
                entry.failure_count = 0;
                entry.disabled_reason = None;
            } else {
                entry.disabled_reason = Some(DisabledReason::Manual);
            }
        }
        // 持久化更改
        self.persist_credentials()?;
        self.emit_event(CredentialEvent::new(
            if disabled {
                CredentialEventType::ManualDisabled
            } else {
                CredentialEventType::ManualEnabled
            },
            id,
        ));
        Ok(())
    }

    /// 设置凭据优先级（Admin API）
    ///
    /// 修改优先级后会立即按新优先级重新选择当前凭据。
    /// 即使持久化失败，内存中的优先级和当前凭据选择也会生效。
    pub fn set_priority(&self, id: u64, priority: u32) -> anyhow::Result<()> {
        {
            let mut entries = self.entries.lock();
            let entry = entries
                .iter_mut()
                .find(|e| e.id == id)
                .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?;
            entry.credentials.priority = priority;
        }
        // 立即按新优先级重新选择当前凭据（无论持久化是否成功）
        self.select_highest_priority();
        // 持久化更改
        self.persist_credentials()?;
        Ok(())
    }

    /// 重置凭据失败计数并重新启用（Admin API）
    pub fn reset_and_enable(&self, id: u64) -> anyhow::Result<()> {
        {
            let mut entries = self.entries.lock();
            let entry = entries
                .iter_mut()
                .find(|e| e.id == id)
                .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?;
            entry.failure_count = 0;
            entry.disabled = false;
            entry.disabled_reason = None;
        }
        // 持久化更改
        self.persist_credentials()?;
        self.emit_event(
            CredentialEvent::new(CredentialEventType::ManualEnabled, id)
                .with_reason("重置失败计数并重新启用"),
        );
        Ok(())
    }

    /// 强制刷新指定凭据的 Token（Admin API）。
    pub async fn force_refresh_token(&self, id: u64) -> anyhow::Result<()> {
        let _guard = self.refresh_lock.lock().await;
        let credentials = {
            let entries = self.entries.lock();
            entries
                .iter()
                .find(|e| e.id == id)
                .map(|e| e.credentials.clone())
                .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?
        };

        // API Key 凭据无需刷新
        if credentials.is_api_key() {
            tracing::debug!("凭据 #{} 是 API Key 类型，跳过强制刷新", id);
            return Ok(());
        }

        let effective_proxy = credentials.effective_proxy(self.proxy.as_ref());
        let mut new_creds =
            match refresh_token(&credentials, &self.config, effective_proxy.as_ref()).await {
                Ok(creds) => {
                    if is_token_expired(&creds) {
                        let err = anyhow::anyhow!("强制刷新后的 Token 仍然无效或已过期");
                        self.emit_event(
                            CredentialEvent::new(CredentialEventType::TokenRefreshFailure, id)
                                .with_reason(format!("{}", err)),
                        );
                        return Err(err);
                    }
                    creds
                }
                Err(e) => {
                    self.emit_event(
                        CredentialEvent::new(CredentialEventType::TokenRefreshFailure, id)
                            .with_reason(format!("{}", e)),
                    );
                    return Err(e);
                }
            };
        new_creds.last_token_refresh_at = Some(Utc::now().to_rfc3339());

        {
            let mut entries = self.entries.lock();
            if let Some(entry) = entries.iter_mut().find(|e| e.id == id) {
                new_creds.account_source = entry.credentials.account_source.clone();
                new_creds.account_source_label = entry.credentials.account_source_label.clone();
                new_creds.kam_idp = entry.credentials.kam_idp.clone();
                new_creds.kam_provider = entry.credentials.kam_provider.clone();
                new_creds.kam_group_id = entry.credentials.kam_group_id.clone();
                new_creds.kam_group_name = entry.credentials.kam_group_name.clone();
                new_creds.labels = entry.credentials.labels.clone();
                new_creds.proxy_url = entry.credentials.proxy_url.clone();
                new_creds.proxy_username = entry.credentials.proxy_username.clone();
                new_creds.proxy_password = entry.credentials.proxy_password.clone();
                entry.credentials = new_creds;
                entry.failure_count = 0;
            }
        }

        if let Err(e) = self.persist_credentials() {
            tracing::warn!("强制刷新 Token 后持久化失败: {}", e);
        }

        self.emit_event(
            CredentialEvent::new(CredentialEventType::TokenRefreshSuccess, id)
                .with_reason("管理员强制刷新 Token"),
        );
        Ok(())
    }

    /// 获取指定凭据的使用额度（Admin API）
    pub async fn get_usage_limits_for(&self, id: u64) -> anyhow::Result<UsageLimitsResponse> {
        let credentials = {
            let entries = self.entries.lock();
            entries
                .iter()
                .find(|e| e.id == id)
                .map(|e| e.credentials.clone())
                .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?
        };

        // API Key 凭据：直接使用 access_token，无需刷新
        let token = if credentials.is_api_key() {
            credentials
                .access_token
                .clone()
                .ok_or_else(|| anyhow::anyhow!("API Key 凭据缺少 access_token"))?
        } else {
            // 检查是否需要刷新 token
            let needs_refresh =
                is_token_expired(&credentials) || is_token_expiring_soon(&credentials);

            if needs_refresh {
                let _guard = self.refresh_lock.lock().await;
                let current_creds = {
                    let entries = self.entries.lock();
                    entries
                        .iter()
                        .find(|e| e.id == id)
                        .map(|e| e.credentials.clone())
                        .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?
                };

                if is_token_expired(&current_creds) || is_token_expiring_soon(&current_creds) {
                    let effective_proxy = current_creds.effective_proxy(self.proxy.as_ref());
                    let new_creds =
                        match refresh_token(&current_creds, &self.config, effective_proxy.as_ref())
                            .await
                        {
                            Ok(new_creds) => {
                                self.emit_event(
                                    CredentialEvent::new(
                                        CredentialEventType::TokenRefreshSuccess,
                                        id,
                                    )
                                    .with_reason("余额查询前 Token 刷新成功"),
                                );
                                new_creds
                            }
                            Err(e) => {
                                self.emit_event(
                                    CredentialEvent::new(
                                        CredentialEventType::TokenRefreshFailure,
                                        id,
                                    )
                                    .with_reason(format!("余额查询前 Token 刷新失败: {}", e)),
                                );
                                return Err(e);
                            }
                        };
                    {
                        let mut entries = self.entries.lock();
                        if let Some(entry) = entries.iter_mut().find(|e| e.id == id) {
                            entry.credentials = new_creds.clone();
                        }
                    }
                    // 持久化失败只记录警告，不影响本次请求
                    if let Err(e) = self.persist_credentials() {
                        tracing::warn!("Token 刷新后持久化失败（不影响本次请求）: {}", e);
                    }
                    new_creds
                        .access_token
                        .ok_or_else(|| anyhow::anyhow!("刷新后无 access_token"))?
                } else {
                    current_creds
                        .access_token
                        .ok_or_else(|| anyhow::anyhow!("凭据无 access_token"))?
                }
            } else {
                credentials
                    .access_token
                    .ok_or_else(|| anyhow::anyhow!("凭据无 access_token"))?
            }
        };

        let credentials = {
            let entries = self.entries.lock();
            entries
                .iter()
                .find(|e| e.id == id)
                .map(|e| e.credentials.clone())
                .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?
        };
        let credentials = self.ensure_profile_arn(id, credentials, &token).await?;

        let effective_proxy = credentials.effective_proxy(self.proxy.as_ref());
        let usage_limits =
            get_usage_limits(&credentials, &self.config, &token, effective_proxy.as_ref()).await?;

        // 更新订阅等级到凭据（仅在发生变化时持久化）
        if let Some(subscription_title) = usage_limits.subscription_title() {
            let changed = {
                let mut entries = self.entries.lock();
                if let Some(entry) = entries.iter_mut().find(|e| e.id == id) {
                    let old_title = entry.credentials.subscription_title.clone();
                    if old_title.as_deref() != Some(subscription_title) {
                        entry.credentials.subscription_title = Some(subscription_title.to_string());
                        tracing::info!(
                            "凭据 #{} 订阅等级已更新: {:?} -> {}",
                            id,
                            old_title,
                            subscription_title
                        );
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            };

            if changed {
                if let Err(e) = self.persist_credentials() {
                    tracing::warn!("订阅等级更新后持久化失败（不影响本次请求）: {}", e);
                }
            }
        }

        Ok(usage_limits)
    }

    /// 设置用户偏好（开启/关闭超额）— Admin API。
    pub async fn set_user_preference_for(
        &self,
        id: u64,
        overage_status: &str,
    ) -> anyhow::Result<()> {
        if overage_status != "ENABLED" && overage_status != "DISABLED" {
            anyhow::bail!("overageStatus 必须是 ENABLED 或 DISABLED");
        }

        let credentials = {
            let entries = self.entries.lock();
            entries
                .iter()
                .find(|e| e.id == id)
                .map(|e| e.credentials.clone())
                .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?
        };

        let needs_refresh = is_token_expired(&credentials) || is_token_expiring_soon(&credentials);
        let token = if needs_refresh {
            let _guard = self.refresh_lock.lock().await;
            let current_creds = {
                let entries = self.entries.lock();
                entries
                    .iter()
                    .find(|e| e.id == id)
                    .map(|e| e.credentials.clone())
                    .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?
            };

            if is_token_expired(&current_creds) || is_token_expiring_soon(&current_creds) {
                let effective_proxy = current_creds.effective_proxy(self.proxy.as_ref());
                let new_creds =
                    refresh_token(&current_creds, &self.config, effective_proxy.as_ref()).await?;
                {
                    let mut entries = self.entries.lock();
                    if let Some(entry) = entries.iter_mut().find(|e| e.id == id) {
                        entry.credentials.access_token = new_creds.access_token.clone();
                        entry.credentials.refresh_token = new_creds.refresh_token.clone();
                        entry.credentials.expires_at = new_creds.expires_at.clone();
                        if let Some(profile_arn) = new_creds.profile_arn {
                            entry.credentials.profile_arn = Some(profile_arn);
                        }
                    }
                }
                if let Err(e) = self.persist_credentials() {
                    tracing::warn!("Token 刷新后持久化失败（不影响本次请求）: {}", e);
                }
                new_creds
                    .access_token
                    .ok_or_else(|| anyhow::anyhow!("刷新后无 access_token"))?
            } else {
                current_creds
                    .access_token
                    .ok_or_else(|| anyhow::anyhow!("凭据无 access_token"))?
            }
        } else {
            credentials
                .access_token
                .ok_or_else(|| anyhow::anyhow!("凭据无 access_token"))?
        };

        let credentials = {
            let entries = self.entries.lock();
            entries
                .iter()
                .find(|e| e.id == id)
                .map(|e| e.credentials.clone())
                .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?
        };
        let credentials = self.ensure_profile_arn(id, credentials, &token).await?;

        let effective_proxy = credentials.effective_proxy(self.proxy.as_ref());
        set_user_preference(
            &credentials,
            &self.config,
            &token,
            effective_proxy.as_ref(),
            overage_status,
        )
        .await?;

        self.emit_event(
            CredentialEvent::new(CredentialEventType::ApiSuccess, id)
                .with_reason(format!("设置 overageStatus={}", overage_status)),
        );
        Ok(())
    }

    /// 添加新凭据（Admin API）
    ///
    /// # 流程
    /// 1. 验证凭据基本字段（refresh_token 不为空）
    /// 2. 基于 refreshToken 的 SHA-256 哈希检测重复
    /// 3. 尝试刷新 Token 验证凭据有效性
    /// 4. 分配新 ID（当前最大 ID + 1）
    /// 5. 添加到 entries 列表
    /// 6. 持久化到配置文件
    ///
    /// # 返回
    /// - `Ok(u64)` - 新凭据 ID
    /// - `Err(_)` - 验证失败或添加失败
    pub async fn add_credential(&self, new_cred: KiroCredentials) -> anyhow::Result<u64> {
        // API Key 凭据：专用验证路径，跳过 OAuth refresh 流程
        if new_cred.is_api_key() {
            return self.add_api_key_credential(new_cred).await;
        }

        // 1. 基本验证
        validate_refresh_token(&new_cred)?;

        // 2. 基于 refreshToken 的 SHA-256 哈希检测重复
        let new_refresh_token = new_cred
            .refresh_token
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("缺少 refreshToken"))?;
        let new_refresh_token_hash = sha256_hex(new_refresh_token);
        let duplicate_exists = {
            let entries = self.entries.lock();
            entries.iter().any(|entry| {
                entry
                    .credentials
                    .refresh_token
                    .as_deref()
                    .map(sha256_hex)
                    .as_deref()
                    == Some(new_refresh_token_hash.as_str())
            })
        };
        if duplicate_exists {
            anyhow::bail!("凭据已存在（refreshToken 重复）");
        }

        // 3. 尝试刷新 Token 验证凭据有效性；external_idp KAM 导入可信任未过期 accessToken
        let effective_proxy = new_cred.effective_proxy(self.proxy.as_ref());
        let mut validated_cred = if can_trust_imported_access_token(&new_cred) {
            tracing::info!("External IdP 凭据导入使用现有 accessToken，跳过即时刷新");
            new_cred.clone()
        } else {
            refresh_token(&new_cred, &self.config, effective_proxy.as_ref()).await?
        };

        // 4. 分配新 ID
        let new_id = {
            let entries = self.entries.lock();
            entries.iter().map(|e| e.id).max().unwrap_or(0) + 1
        };

        // 5. 设置 ID 并保留用户输入的元数据
        validated_cred.id = Some(new_id);
        validated_cred.priority = new_cred.priority;
        // refresh_token 互备回退成功时会写回真正生效的 auth_method，这里只做规范化，
        // 不能用原始输入覆盖回退结果。
        validated_cred.canonicalize_auth_method();
        validated_cred.client_id = new_cred.client_id;
        validated_cred.client_secret = new_cred.client_secret;
        validated_cred.token_endpoint = new_cred.token_endpoint;
        validated_cred.issuer_url = new_cred.issuer_url;
        validated_cred.scopes = new_cred.scopes;
        if validated_cred.profile_arn.is_none() {
            validated_cred.profile_arn = new_cred.profile_arn;
        }
        validated_cred.region = new_cred.region;
        validated_cred.auth_region = new_cred.auth_region;
        validated_cred.api_region = new_cred.api_region;
        validated_cred.machine_id = new_cred.machine_id;
        validated_cred.email = new_cred.email;
        validated_cred.subscription_title = new_cred.subscription_title;
        validated_cred.account_source = new_cred.account_source;
        validated_cred.account_source_label = new_cred.account_source_label;
        validated_cred.kam_idp = new_cred.kam_idp;
        validated_cred.kam_provider = new_cred.kam_provider;
        validated_cred.kam_group_id = new_cred.kam_group_id;
        validated_cred.kam_group_name = new_cred.kam_group_name;
        validated_cred.labels = new_cred.labels;
        validated_cred.last_token_refresh_at = Some(Utc::now().to_rfc3339());
        validated_cred.proxy_url = new_cred.proxy_url;
        validated_cred.proxy_username = new_cred.proxy_username;
        validated_cred.proxy_password = new_cred.proxy_password;

        // IdC 账号：刷新 region 未显式配置时，从 clientId 内嵌区域回填并落库，
        // 让后续 token 刷新命中账号真实区域，而非全局默认 region。
        if validated_cred.auth_region.is_none() && validated_cred.region.is_none() {
            if let Some(derived) = validated_cred
                .client_id
                .as_deref()
                .and_then(region_from_client_id)
            {
                validated_cred.auth_region = Some(derived);
            }
        }

        // Builder ID：数据面强制要求 profileArn，且无法通过 ListAvailableProfiles 查出，
        // 导入时直接写入内置共用 ARN，避免反代请求 403。
        if validated_cred.profile_arn.is_none() && validated_cred.is_builder_id_identity() {
            validated_cred.profile_arn = Some(KiroCredentials::BUILDER_ID_PROFILE_ARN.to_string());
        }

        {
            let mut entries = self.entries.lock();
            entries.push(CredentialEntry {
                id: new_id,
                credentials: validated_cred,
                failure_count: 0,
                disabled: false,
                disabled_reason: None,
                success_count: 0,
                last_used_at: None,
            });
        }

        // 6. 自动升级为多凭据格式（添加凭据后必须能持久化）
        if !self.is_multiple_format.load(Ordering::Relaxed) {
            self.is_multiple_format.store(true, Ordering::Relaxed);
            tracing::info!("已自动升级为多凭据格式以支持持久化");
        }

        // 7. 持久化（失败不阻塞，凭据已在内存中生效）
        match self.persist_credentials() {
            Ok(true) => tracing::info!(
                "凭据 #{} 已持久化到文件（共 {} 个凭据）",
                new_id,
                { self.entries.lock().len() }
            ),
            Ok(false) => tracing::warn!("凭据 #{} 未持久化（非多凭据格式或路径未设置）", new_id),
            Err(e) => tracing::error!("凭据 #{} 持久化失败: {}", new_id, e),
        }

        tracing::info!("成功添加凭据 #{}", new_id);
        self.emit_event(
            CredentialEvent::new(CredentialEventType::TokenRefreshSuccess, new_id)
                .with_reason("凭据添加验证成功"),
        );
        Ok(new_id)
    }

    /// 添加 API Key 凭据（内部方法）
    ///
    /// API Key 凭据不需要 refresh_token，直接使用 access_token 作为 Bearer token。
    /// 跳过 OAuth 刷新验证，仅做格式校验和去重。
    async fn add_api_key_credential(&self, new_cred: KiroCredentials) -> anyhow::Result<u64> {
        // 1. 验证 access_token（即 API Key）
        let api_key = new_cred
            .access_token
            .as_deref()
            .filter(|k| !k.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("API Key 凭据缺少 accessToken"))?;

        if !api_key.starts_with("ksk_") || api_key.len() < 20 {
            anyhow::bail!("API Key 格式无效（应以 ksk_ 开头，至少 20 字符）");
        }

        // 2. 基于 access_token 哈希去重
        let key_hash = sha256_hex(api_key);
        let duplicate_exists = {
            let entries = self.entries.lock();
            entries.iter().any(|entry| {
                entry.credentials.is_api_key()
                    && entry
                        .credentials
                        .access_token
                        .as_deref()
                        .map(sha256_hex)
                        .as_deref()
                        == Some(key_hash.as_str())
            })
        };
        if duplicate_exists {
            anyhow::bail!("API Key 已存在（重复）");
        }

        // 3. 分配新 ID
        let new_id = {
            let entries = self.entries.lock();
            entries.iter().map(|e| e.id).max().unwrap_or(0) + 1
        };

        // 4. 构建凭据
        let mut validated_cred = new_cred.clone();
        validated_cred.id = Some(new_id);
        validated_cred.auth_method = Some("api_key".to_string());
        validated_cred.expires_at = None; // API Key 永不过期
        validated_cred.refresh_token = None; // 不需要 refresh_token
        if validated_cred.machine_id.is_none() {
            if let Some(machine_id) =
                machine_id::generate_from_credentials(&validated_cred, &self.config)
            {
                validated_cred.machine_id = Some(machine_id);
            }
        }

        // 5. 添加到 entries
        {
            let mut entries = self.entries.lock();
            entries.push(CredentialEntry {
                id: new_id,
                credentials: validated_cred,
                failure_count: 0,
                disabled: false,
                disabled_reason: None,
                success_count: 0,
                last_used_at: None,
            });
        }

        // 6. 自动升级为多凭据格式
        if !self.is_multiple_format.load(Ordering::Relaxed) {
            self.is_multiple_format.store(true, Ordering::Relaxed);
            tracing::info!("已自动升级为多凭据格式以支持持久化");
        }

        // 7. 持久化
        match self.persist_credentials() {
            Ok(true) => tracing::info!(
                "API Key 凭据 #{} 已持久化到文件（共 {} 个凭据）",
                new_id,
                { self.entries.lock().len() }
            ),
            Ok(false) => {
                tracing::warn!("API Key 凭据 #{} 未持久化（非多凭据格式或路径未设置）", new_id)
            }
            Err(e) => tracing::error!("API Key 凭据 #{} 持久化失败: {}", new_id, e),
        }

        tracing::info!("成功添加 API Key 凭据 #{}", new_id);
        Ok(new_id)
    }

    /// 更新凭据配置（Admin API）
    ///
    /// 只更新提供的字段，不会触发 token 刷新验证（除非 refreshToken 变更）
    pub async fn update_credential(
        &self,
        id: u64,
        update: crate::admin::types::UpdateCredentialRequest,
    ) -> anyhow::Result<()> {
        // 检查凭据是否存在
        let (exists, is_api_key) = {
            let entries = self.entries.lock();
            match entries.iter().find(|e| e.id == id) {
                Some(e) => (true, e.credentials.is_api_key()),
                None => (false, false),
            }
        };
        if !exists {
            anyhow::bail!("凭据不存在: {}", id);
        }

        // API Key 凭据：直接更新字段，不调用 refresh 验证
        if is_api_key {
            let mut entries = self.entries.lock();
            if let Some(entry) = entries.iter_mut().find(|e| e.id == id) {
                // 更新 access_token（API Key 值）
                if let Some(ref at) = update.access_token {
                    if !at.trim().is_empty() {
                        entry.credentials.access_token = Some(at.clone());
                    }
                }
                Self::apply_update_fields(&mut entry.credentials, &update);
            }
            self.persist_credentials()?;
            tracing::info!("成功更新 API Key 凭据 #{}", id);
            return Ok(());
        }

        // 如果 refreshToken 变更，需要重新验证
        let needs_revalidation = update.refresh_token.is_some();

        if needs_revalidation {
            // 先构建临时凭据用于验证
            let temp_cred = {
                let entries = self.entries.lock();
                let entry = entries.iter().find(|e| e.id == id).unwrap();
                let mut cred = entry.credentials.clone();
                if let Some(ref rt) = update.refresh_token {
                    cred.refresh_token = Some(rt.clone());
                }
                if let Some(ref am) = update.auth_method {
                    cred.auth_method = Some(am.clone());
                }
                if let Some(ref ci) = update.client_id {
                    cred.client_id = Some(ci.clone());
                }
                if let Some(ref cs) = update.client_secret {
                    cred.client_secret = Some(cs.clone());
                }
                if let Some(ref endpoint) = update.token_endpoint {
                    cred.token_endpoint = if endpoint.is_empty() {
                        None
                    } else {
                        Some(endpoint.clone())
                    };
                }
                if let Some(ref issuer) = update.issuer_url {
                    cred.issuer_url = if issuer.is_empty() {
                        None
                    } else {
                        Some(issuer.clone())
                    };
                }
                if let Some(ref scopes) = update.scopes {
                    cred.scopes = if scopes.is_empty() {
                        None
                    } else {
                        Some(scopes.clone())
                    };
                }
                if let Some(ref ar) = update.auth_region {
                    cred.auth_region = if ar.is_empty() {
                        None
                    } else {
                        Some(ar.clone())
                    };
                }
                if let Some(ref ar) = update.api_region {
                    cred.api_region = if ar.is_empty() {
                        None
                    } else {
                        Some(ar.clone())
                    };
                }
                if let Some(ref email) = update.email {
                    cred.email = if email.is_empty() {
                        None
                    } else {
                        Some(email.clone())
                    };
                }
                cred
            };

            let effective_proxy = temp_cred.effective_proxy(self.proxy.as_ref());
            let validated =
                match refresh_token(&temp_cred, &self.config, effective_proxy.as_ref()).await {
                    Ok(validated) => {
                        self.emit_event(
                            CredentialEvent::new(CredentialEventType::TokenRefreshSuccess, id)
                                .with_reason("凭据更新验证成功"),
                        );
                        validated
                    }
                    Err(e) => {
                        self.emit_event(
                            CredentialEvent::new(CredentialEventType::TokenRefreshFailure, id)
                                .with_reason(format!("凭据更新验证失败: {}", e)),
                        );
                        return Err(e);
                    }
                };

            // 更新凭据（保留验证后的 access_token 和 expires_at）
            let mut entries = self.entries.lock();
            if let Some(entry) = entries.iter_mut().find(|e| e.id == id) {
                entry.credentials.access_token = validated.access_token;
                entry.credentials.expires_at = validated.expires_at;
                if let Some(profile_arn) = validated.profile_arn {
                    entry.credentials.profile_arn = Some(profile_arn);
                }
                if let Some(rt) = validated.refresh_token {
                    entry.credentials.refresh_token = Some(rt);
                }
                // 应用用户更新的字段
                Self::apply_update_fields(&mut entry.credentials, &update);
                // 重置失败计数
                entry.failure_count = 0;
            }
        } else {
            // 不涉及 refreshToken 变更，直接更新配置字段
            let mut entries = self.entries.lock();
            if let Some(entry) = entries.iter_mut().find(|e| e.id == id) {
                Self::apply_update_fields(&mut entry.credentials, &update);
            }
        }

        self.persist_credentials()?;
        tracing::info!("成功更新凭据 #{}", id);
        Ok(())
    }

    /// 将 UpdateCredentialRequest 中的非 None 字段应用到凭据
    fn apply_update_fields(
        cred: &mut KiroCredentials,
        update: &crate::admin::types::UpdateCredentialRequest,
    ) {
        if let Some(ref am) = update.auth_method {
            cred.auth_method = Some(
                if am.eq_ignore_ascii_case("builder-id") || am.eq_ignore_ascii_case("iam") {
                    "idc".to_string()
                } else if am.eq_ignore_ascii_case("external-idp")
                    || am.eq_ignore_ascii_case("externalidp")
                {
                    "external_idp".to_string()
                } else {
                    am.clone()
                },
            );
        }
        if let Some(ref ci) = update.client_id {
            cred.client_id = if ci.is_empty() {
                None
            } else {
                Some(ci.clone())
            };
        }
        if let Some(ref cs) = update.client_secret {
            cred.client_secret = if cs.is_empty() {
                None
            } else {
                Some(cs.clone())
            };
        }
        if let Some(ref endpoint) = update.token_endpoint {
            cred.token_endpoint = if endpoint.is_empty() {
                None
            } else {
                Some(endpoint.clone())
            };
        }
        if let Some(ref issuer) = update.issuer_url {
            cred.issuer_url = if issuer.is_empty() {
                None
            } else {
                Some(issuer.clone())
            };
        }
        if let Some(ref scopes) = update.scopes {
            cred.scopes = if scopes.is_empty() {
                None
            } else {
                Some(scopes.clone())
            };
        }
        if let Some(ref ar) = update.auth_region {
            cred.auth_region = if ar.is_empty() {
                None
            } else {
                Some(ar.clone())
            };
        }
        if let Some(ref ar) = update.api_region {
            cred.api_region = if ar.is_empty() {
                None
            } else {
                Some(ar.clone())
            };
        }
        if let Some(ref mi) = update.machine_id {
            cred.machine_id = if mi.is_empty() {
                None
            } else {
                Some(mi.clone())
            };
        }
        if let Some(ref email) = update.email {
            cred.email = if email.is_empty() {
                None
            } else {
                Some(email.clone())
            };
        }
        if let Some(ref source) = update.account_source {
            cred.account_source = if source.is_empty() {
                None
            } else {
                Some(source.clone())
            };
        }
        if let Some(ref label) = update.account_source_label {
            cred.account_source_label = if label.is_empty() {
                None
            } else {
                Some(label.clone())
            };
        }
        if let Some(ref idp) = update.kam_idp {
            cred.kam_idp = if idp.is_empty() {
                None
            } else {
                Some(idp.clone())
            };
        }
        if let Some(ref provider) = update.kam_provider {
            cred.kam_provider = if provider.is_empty() {
                None
            } else {
                Some(provider.clone())
            };
        }
        if let Some(ref group_id) = update.kam_group_id {
            cred.kam_group_id = if group_id.is_empty() {
                None
            } else {
                Some(group_id.clone())
            };
        }
        if let Some(ref group_name) = update.kam_group_name {
            cred.kam_group_name = if group_name.is_empty() {
                None
            } else {
                Some(group_name.clone())
            };
        }
        if let Some(ref labels) = update.labels {
            cred.labels = labels.clone();
        }
        if let Some(ref pu) = update.proxy_url {
            cred.proxy_url = if pu.is_empty() {
                None
            } else {
                Some(pu.clone())
            };
        }
        if let Some(ref pu) = update.proxy_username {
            cred.proxy_username = if pu.is_empty() {
                None
            } else {
                Some(pu.clone())
            };
        }
        if let Some(ref pp) = update.proxy_password {
            cred.proxy_password = if pp.is_empty() {
                None
            } else {
                Some(pp.clone())
            };
        }
    }

    /// 删除凭据（Admin API）
    ///
    /// # 前置条件
    /// - 凭据必须已禁用（disabled = true）
    ///
    /// # 行为
    /// 1. 验证凭据存在
    /// 2. 验证凭据已禁用
    /// 3. 从 entries 移除
    /// 4. 如果删除的是当前凭据，切换到优先级最高的可用凭据
    /// 5. 如果删除后没有凭据，将 current_id 重置为 0
    /// 6. 持久化到文件
    ///
    /// # 返回
    /// - `Ok(())` - 删除成功
    /// - `Err(_)` - 凭据不存在、未禁用或持久化失败
    pub fn delete_credential(&self, id: u64) -> anyhow::Result<()> {
        let was_current = {
            let mut entries = self.entries.lock();

            // 查找凭据
            let entry = entries
                .iter()
                .find(|e| e.id == id)
                .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?;

            // 检查是否已禁用
            if !entry.disabled {
                anyhow::bail!("只能删除已禁用的凭据（请先禁用凭据 #{}）", id);
            }

            // 记录是否是当前凭据
            let current_id = *self.current_id.lock();
            let was_current = current_id == id;

            // 删除凭据
            entries.retain(|e| e.id != id);

            was_current
        };

        // 如果删除的是当前凭据，切换到优先级最高的可用凭据
        if was_current {
            self.select_highest_priority();
        }

        // 如果删除后没有任何凭据，将 current_id 重置为 0（与初始化行为保持一致）
        {
            let entries = self.entries.lock();
            if entries.is_empty() {
                let mut current_id = self.current_id.lock();
                *current_id = 0;
                tracing::info!("所有凭据已删除，current_id 已重置为 0");
            }
        }

        // 持久化更改
        self.persist_credentials()?;

        tracing::info!("已删除凭据 #{}", id);
        Ok(())
    }

    /// 导出当前凭据快照。
    pub fn export_credentials(&self) -> Vec<KiroCredentials> {
        let entries = self.entries.lock();
        entries.iter().map(|e| e.credentials.clone()).collect()
    }

    /// 写入凭据级代理配置。`None` 表示恢复全局代理策略，`direct=true` 表示强制直连。
    pub fn set_proxy_for_credential(
        &self,
        id: u64,
        proxy_url: Option<String>,
        username: Option<String>,
        password: Option<String>,
        direct: bool,
    ) -> anyhow::Result<()> {
        {
            let mut entries = self.entries.lock();
            let entry = entries
                .iter_mut()
                .find(|e| e.id == id)
                .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?;
            if direct {
                entry.credentials.proxy_url = Some(KiroCredentials::PROXY_DIRECT.to_string());
                entry.credentials.proxy_username = None;
                entry.credentials.proxy_password = None;
            } else {
                entry.credentials.proxy_url = proxy_url;
                entry.credentials.proxy_username = username;
                entry.credentials.proxy_password = password;
            }
        }
        self.persist_credentials()?;
        self.emit_event(
            CredentialEvent::new(CredentialEventType::ApiSuccess, id)
                .with_reason("更新账号代理绑定"),
        );
        Ok(())
    }

    /// 清理绑定到指定代理 URL 的凭据代理设置。
    pub fn clear_proxy_url_bindings(&self, proxy_url: &str) -> anyhow::Result<usize> {
        let mut cleared = 0usize;
        {
            let mut entries = self.entries.lock();
            for entry in entries.iter_mut() {
                if entry.credentials.proxy_url.as_deref() == Some(proxy_url) {
                    entry.credentials.proxy_url = None;
                    entry.credentials.proxy_username = None;
                    entry.credentials.proxy_password = None;
                    cleared += 1;
                }
            }
        }
        if cleared > 0 {
            self.persist_credentials()?;
        }
        Ok(cleared)
    }

    /// 记录一次存活检测时间。
    pub fn mark_liveness_checked(&self, id: u64) -> anyhow::Result<()> {
        {
            let mut entries = self.entries.lock();
            let entry = entries
                .iter_mut()
                .find(|e| e.id == id)
                .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?;
            entry.credentials.last_liveness_check_at = Some(Utc::now().to_rfc3339());
        }
        self.persist_credentials()?;
        Ok(())
    }

    pub fn global_proxy(&self) -> Option<ProxyConfig> {
        self.proxy.clone()
    }

    /// 获取负载均衡模式（Admin API）
    pub fn get_load_balancing_mode(&self) -> String {
        self.load_balancing_mode.lock().clone()
    }

    fn persist_load_balancing_mode(&self, mode: &str) -> anyhow::Result<()> {
        use anyhow::Context;

        let config_path = match self.config.config_path() {
            Some(path) => path.to_path_buf(),
            None => {
                tracing::warn!("配置文件路径未知，负载均衡模式仅在当前进程生效: {}", mode);
                return Ok(());
            }
        };

        let mut config = Config::load(&config_path)
            .with_context(|| format!("重新加载配置失败: {}", config_path.display()))?;
        config.load_balancing_mode = mode.to_string();
        config
            .save()
            .with_context(|| format!("持久化负载均衡模式失败: {}", config_path.display()))?;

        Ok(())
    }

    /// 设置负载均衡模式（Admin API）
    pub fn set_load_balancing_mode(&self, mode: String) -> anyhow::Result<()> {
        // 验证模式值
        if mode != "priority" && mode != "balanced" {
            anyhow::bail!("无效的负载均衡模式: {}", mode);
        }

        let previous_mode = self.get_load_balancing_mode();
        if previous_mode == mode {
            return Ok(());
        }

        *self.load_balancing_mode.lock() = mode.clone();

        if let Err(err) = self.persist_load_balancing_mode(&mode) {
            tracing::warn!("负载均衡模式持久化失败，仅当前进程生效: {}", err);
        }

        tracing::info!("负载均衡模式已设置为: {}", mode);
        Ok(())
    }

    // ============ 缓存模拟配置 ============

    pub fn get_cache_simulation_enabled(&self) -> bool {
        *self.cache_simulation_enabled.lock()
    }

    pub fn get_cache_read_ratio(&self) -> f64 {
        *self.cache_read_ratio.lock()
    }

    pub fn get_cache_creation_ratio(&self) -> f64 {
        *self.cache_creation_ratio.lock()
    }

    pub fn set_cache_simulation_config(
        &self,
        enabled: bool,
        read_ratio: f64,
        creation_ratio: f64,
    ) -> anyhow::Result<()> {
        if read_ratio < 0.0 || read_ratio > 1.0 {
            anyhow::bail!("缓存读取比例必须在 0.0~1.0 之间，当前值: {}", read_ratio);
        }
        if creation_ratio < 0.0 || creation_ratio > 1.0 {
            anyhow::bail!(
                "缓存写入比例必须在 0.0~1.0 之间，当前值: {}",
                creation_ratio
            );
        }
        if read_ratio + creation_ratio > 1.0 {
            anyhow::bail!(
                "缓存读取 + 写入比例之和不能超过 1.0，当前值: {} + {} = {}",
                read_ratio,
                creation_ratio,
                read_ratio + creation_ratio
            );
        }

        *self.cache_simulation_enabled.lock() = enabled;
        *self.cache_read_ratio.lock() = read_ratio;
        *self.cache_creation_ratio.lock() = creation_ratio;

        if let Err(err) = self.persist_cache_simulation_config(enabled, read_ratio, creation_ratio)
        {
            tracing::warn!("缓存模拟配置持久化失败，仅当前进程生效: {}", err);
        }

        tracing::info!(
            "缓存模拟配置已更新: enabled={}, read_ratio={}, creation_ratio={}",
            enabled,
            read_ratio,
            creation_ratio
        );
        Ok(())
    }

    fn persist_cache_simulation_config(
        &self,
        enabled: bool,
        read_ratio: f64,
        creation_ratio: f64,
    ) -> anyhow::Result<()> {
        use anyhow::Context;

        let config_path = match self.config.config_path() {
            Some(path) => path.to_path_buf(),
            None => {
                tracing::warn!("配置文件路径未知，缓存模拟配置仅在当前进程生效");
                return Ok(());
            }
        };

        let mut config = Config::load(&config_path)
            .with_context(|| format!("重新加载配置失败: {}", config_path.display()))?;
        config.cache_simulation_enabled = enabled;
        config.cache_read_ratio = read_ratio;
        config.cache_creation_ratio = creation_ratio;
        config
            .save()
            .with_context(|| format!("持久化缓存模拟配置失败: {}", config_path.display()))?;

        Ok(())
    }
}

impl Drop for MultiTokenManager {
    fn drop(&mut self) {
        if self.stats_dirty.load(Ordering::Relaxed) {
            self.save_stats();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 构造一个内嵌指定 region 的伪 clientId，模拟 AWS SSO OIDC 注册返回的格式。
    fn fake_client_id(prefix: &[u8], region: &str) -> String {
        use base64::Engine;
        let mut bytes = prefix.to_vec();
        bytes.extend_from_slice(region.as_bytes());
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    #[test]
    fn test_region_from_client_id_real_sample() {
        let cid = "X52VTRzp9kzxvffuhM9Q6mV1LWNlbnRyYWwtMQ";
        assert_eq!(region_from_client_id(cid).as_deref(), Some("eu-central-1"));
    }

    #[test]
    fn test_region_from_client_id_common_regions() {
        for region in ["us-east-1", "eu-central-1", "ap-southeast-2", "eu-west-3"] {
            let cid = fake_client_id(&[0x01, 0x02, 0xff, 0x80], region);
            assert_eq!(region_from_client_id(&cid).as_deref(), Some(region));
        }
        // 随机前缀末字节恰为小写字母时，仍应取到最长合法 region 后缀
        let cid = fake_client_id(b"zzzz", "eu-west-3");
        assert_eq!(region_from_client_id(&cid).as_deref(), Some("eu-west-3"));
    }

    #[test]
    fn test_region_from_client_id_invalid() {
        use base64::Engine;
        assert_eq!(region_from_client_id(""), None);
        assert_eq!(region_from_client_id("not-base64-!!!"), None);
        let cid = base64::engine::general_purpose::STANDARD.encode(b"\x01\x02\x03hello");
        assert_eq!(region_from_client_id(&cid), None);
    }

    #[test]
    fn test_is_aws_region() {
        assert!(is_aws_region("eu-central-1"));
        assert!(is_aws_region("us-east-1"));
        assert!(!is_aws_region("central-1"));
        assert!(!is_aws_region("eu-central-"));
        assert!(!is_aws_region("EU-CENTRAL-1"));
    }

    #[test]
    fn test_fallback_auth_method() {
        let mut creds = KiroCredentials::default();
        assert_eq!(fallback_auth_method("social", &creds), None);
        creds.client_id = Some("cid".to_string());
        creds.client_secret = Some("secret".to_string());
        assert_eq!(fallback_auth_method("social", &creds), Some("idc"));

        let creds = KiroCredentials::default();
        assert_eq!(fallback_auth_method("idc", &creds), Some("social"));
        assert_eq!(fallback_auth_method("builder-id", &creds), Some("social"));
        assert_eq!(fallback_auth_method("external_idp", &creds), None);
    }

    #[test]
    fn test_is_endpoint_mismatch_error_classification() {
        assert!(is_endpoint_mismatch_error(&anyhow::anyhow!(
            "OAuth 凭证已过期或无效，需要重新认证: 401 {{\"message\":\"Bad credentials\"}}"
        )));
        assert!(is_endpoint_mismatch_error(&anyhow::anyhow!(
            "IdC Token 刷新失败: 400 {{\"error\":\"invalid_grant\"}}"
        )));
        assert!(!is_endpoint_mismatch_error(&anyhow::anyhow!(
            "请求过于频繁，已被限流: 429"
        )));
        assert!(!is_endpoint_mismatch_error(&anyhow::anyhow!(
            "服务器错误，AWS OAuth 服务暂时不可用: 503"
        )));
    }

    #[tokio::test]
    async fn test_resolve_profile_arn_builder_id_uses_builtin_arn() {
        let creds = KiroCredentials {
            auth_method: Some("idc".to_string()),
            kam_provider: Some("BuilderId".to_string()),
            ..Default::default()
        };
        let got = resolve_profile_arn(&creds, &Config::default(), "token", None)
            .await
            .unwrap();
        assert_eq!(got, KiroCredentials::BUILDER_ID_PROFILE_ARN);
    }

    #[test]
    fn test_token_manager_new() {
        let config = Config::default();
        let credentials = KiroCredentials::default();
        let tm = TokenManager::new(config, credentials, None);
        assert!(tm.credentials().access_token.is_none());
    }

    #[test]
    fn test_is_token_expired_with_expired_token() {
        let mut credentials = KiroCredentials::default();
        credentials.expires_at = Some("2020-01-01T00:00:00Z".to_string());
        assert!(is_token_expired(&credentials));
    }

    #[test]
    fn test_is_token_expired_with_valid_token() {
        let mut credentials = KiroCredentials::default();
        let future = Utc::now() + Duration::hours(1);
        credentials.expires_at = Some(future.to_rfc3339());
        assert!(!is_token_expired(&credentials));
    }

    #[test]
    fn test_is_token_expired_within_5_minutes() {
        let mut credentials = KiroCredentials::default();
        let expires = Utc::now() + Duration::minutes(3);
        credentials.expires_at = Some(expires.to_rfc3339());
        assert!(is_token_expired(&credentials));
    }

    #[test]
    fn test_is_token_expired_no_expires_at() {
        let credentials = KiroCredentials::default();
        assert!(is_token_expired(&credentials));
    }

    #[test]
    fn test_is_token_expiring_soon_within_10_minutes() {
        let mut credentials = KiroCredentials::default();
        let expires = Utc::now() + Duration::minutes(8);
        credentials.expires_at = Some(expires.to_rfc3339());
        assert!(is_token_expiring_soon(&credentials));
    }

    #[test]
    fn test_is_token_expiring_soon_beyond_10_minutes() {
        let mut credentials = KiroCredentials::default();
        let expires = Utc::now() + Duration::minutes(15);
        credentials.expires_at = Some(expires.to_rfc3339());
        assert!(!is_token_expiring_soon(&credentials));
    }

    #[test]
    fn test_validate_refresh_token_missing() {
        let credentials = KiroCredentials::default();
        let result = validate_refresh_token(&credentials);
        assert!(result.is_err());
    }

    #[test]
    fn test_validate_refresh_token_valid() {
        let mut credentials = KiroCredentials::default();
        credentials.refresh_token = Some("a".repeat(150));
        let result = validate_refresh_token(&credentials);
        assert!(result.is_ok());
    }

    #[test]
    fn test_profile_region_candidates_enterprise_idc_probe_fallbacks_with_region() {
        let config = Config::default();
        let credentials = KiroCredentials {
            auth_method: Some("idc".to_string()),
            kam_provider: Some("Enterprise".to_string()),
            region: Some("us-east-1".to_string()),
            ..Default::default()
        };

        let regions = profile_region_candidates(&credentials, &config);

        assert_eq!(regions, vec!["us-east-1", "eu-central-1"]);
    }

    #[test]
    fn test_q_list_available_profiles_endpoint_uses_json_rpc_root() {
        let (url, host) = list_available_profiles_endpoint(" eu-central-1 ");

        assert_eq!(url, "https://q.eu-central-1.amazonaws.com/");
        assert_eq!(host, "q.eu-central-1.amazonaws.com");
    }

    #[test]
    fn test_sha256_hex() {
        let result = sha256_hex("test");
        assert_eq!(
            result,
            "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08"
        );
    }

    #[tokio::test]
    async fn test_add_credential_reject_duplicate_refresh_token() {
        let config = Config::default();

        let mut existing = KiroCredentials::default();
        existing.refresh_token = Some("a".repeat(150));

        let manager = MultiTokenManager::new(config, vec![existing], None, None, false).unwrap();

        let mut duplicate = KiroCredentials::default();
        duplicate.refresh_token = Some("a".repeat(150));

        let result = manager.add_credential(duplicate).await;
        assert!(result.is_err());
        assert!(result.err().unwrap().to_string().contains("凭据已存在"));
    }

    #[test]
    fn test_extract_refreshed_profile_arn_trims_value() {
        let mut credentials = KiroCredentials::default();
        credentials.profile_arn =
            Some(" arn:aws:codewhisperer:us-east-1:123456789012:profile/test ".to_string());

        let got = extract_refreshed_profile_arn(&credentials).unwrap();

        assert_eq!(
            got,
            "arn:aws:codewhisperer:us-east-1:123456789012:profile/test"
        );
    }

    #[test]
    fn test_extract_refreshed_profile_arn_rejects_missing_value() {
        let mut credentials = KiroCredentials::default();
        credentials.profile_arn = Some("  ".to_string());

        let err = extract_refreshed_profile_arn(&credentials)
            .err()
            .unwrap()
            .to_string();

        assert!(err.contains("profileArn"));
    }

    // MultiTokenManager 测试

    #[test]
    fn test_multi_token_manager_new() {
        let config = Config::default();
        let mut cred1 = KiroCredentials::default();
        cred1.priority = 0;
        let mut cred2 = KiroCredentials::default();
        cred2.priority = 1;

        let manager =
            MultiTokenManager::new(config, vec![cred1, cred2], None, None, false).unwrap();
        assert_eq!(manager.total_count(), 2);
        assert_eq!(manager.available_count(), 2);
    }

    #[test]
    fn test_multi_token_manager_empty_credentials() {
        let config = Config::default();
        let result = MultiTokenManager::new(config, vec![], None, None, false);
        // 支持 0 个凭据启动（可通过管理面板添加）
        assert!(result.is_ok());
        let manager = result.unwrap();
        assert_eq!(manager.total_count(), 0);
        assert_eq!(manager.available_count(), 0);
    }

    #[test]
    fn test_multi_token_manager_duplicate_ids() {
        let config = Config::default();
        let mut cred1 = KiroCredentials::default();
        cred1.id = Some(1);
        let mut cred2 = KiroCredentials::default();
        cred2.id = Some(1); // 重复 ID

        let result = MultiTokenManager::new(config, vec![cred1, cred2], None, None, false);
        assert!(result.is_err());
        let err_msg = result.err().unwrap().to_string();
        assert!(
            err_msg.contains("重复的凭据 ID"),
            "错误消息应包含 '重复的凭据 ID'，实际: {}",
            err_msg
        );
    }

    #[test]
    fn test_multi_token_manager_report_failure() {
        let config = Config::default();
        let cred1 = KiroCredentials::default();
        let cred2 = KiroCredentials::default();

        let manager =
            MultiTokenManager::new(config, vec![cred1, cred2], None, None, false).unwrap();

        // 凭据会自动分配 ID（从 1 开始）
        // 前两次失败不会禁用（使用 ID 1）
        assert!(manager.report_failure(1));
        assert!(manager.report_failure(1));
        assert_eq!(manager.available_count(), 2);

        // 第三次失败会禁用第一个凭据
        assert!(manager.report_failure(1));
        assert_eq!(manager.available_count(), 1);

        // 继续失败第二个凭据（使用 ID 2）
        assert!(manager.report_failure(2));
        assert!(manager.report_failure(2));
        assert!(!manager.report_failure(2)); // 所有凭据都禁用了
        assert_eq!(manager.available_count(), 0);
    }

    #[test]
    fn test_multi_token_manager_report_success() {
        let config = Config::default();
        let cred = KiroCredentials::default();

        let manager = MultiTokenManager::new(config, vec![cred], None, None, false).unwrap();

        // 失败两次（使用 ID 1）
        manager.report_failure(1);
        manager.report_failure(1);

        // 成功后重置计数（使用 ID 1）
        manager.report_success(1);

        // 再失败两次不会禁用
        manager.report_failure(1);
        manager.report_failure(1);
        assert_eq!(manager.available_count(), 1);
    }

    #[test]
    fn test_multi_token_manager_switch_to_next() {
        let config = Config::default();
        let mut cred1 = KiroCredentials::default();
        cred1.refresh_token = Some("token1".to_string());
        let mut cred2 = KiroCredentials::default();
        cred2.refresh_token = Some("token2".to_string());

        let manager =
            MultiTokenManager::new(config, vec![cred1, cred2], None, None, false).unwrap();

        // 初始是第一个凭据
        assert_eq!(
            manager.credentials().refresh_token,
            Some("token1".to_string())
        );

        // 切换到下一个
        assert!(manager.switch_to_next());
        assert_eq!(
            manager.credentials().refresh_token,
            Some("token2".to_string())
        );
    }

    #[test]
    fn test_set_load_balancing_mode_persists_to_config_file() {
        let config_path =
            std::env::temp_dir().join(format!("kiro-load-balancing-{}.json", uuid::Uuid::new_v4()));
        std::fs::write(&config_path, r#"{"loadBalancingMode":"priority"}"#).unwrap();

        let config = Config::load(&config_path).unwrap();
        let manager =
            MultiTokenManager::new(config, vec![KiroCredentials::default()], None, None, false)
                .unwrap();

        manager
            .set_load_balancing_mode("balanced".to_string())
            .unwrap();

        let persisted = Config::load(&config_path).unwrap();
        assert_eq!(persisted.load_balancing_mode, "balanced");
        assert_eq!(manager.get_load_balancing_mode(), "balanced");

        std::fs::remove_file(&config_path).unwrap();
    }

    #[tokio::test]
    async fn test_multi_token_manager_acquire_context_auto_recovers_all_disabled() {
        let config = Config::default();
        let mut cred1 = KiroCredentials::default();
        cred1.access_token = Some("t1".to_string());
        cred1.expires_at = Some((Utc::now() + Duration::hours(1)).to_rfc3339());
        let mut cred2 = KiroCredentials::default();
        cred2.access_token = Some("t2".to_string());
        cred2.expires_at = Some((Utc::now() + Duration::hours(1)).to_rfc3339());

        let manager =
            MultiTokenManager::new(config, vec![cred1, cred2], None, None, false).unwrap();

        // 凭据会自动分配 ID（从 1 开始）
        for _ in 0..MAX_FAILURES_PER_CREDENTIAL {
            manager.report_failure(1);
        }
        for _ in 0..MAX_FAILURES_PER_CREDENTIAL {
            manager.report_failure(2);
        }

        assert_eq!(manager.available_count(), 0);

        // 应触发自愈：重置失败计数并重新启用，避免必须重启进程
        let ctx = manager.acquire_context(None).await.unwrap();
        assert!(ctx.token == "t1" || ctx.token == "t2");
        assert_eq!(manager.available_count(), 2);
    }

    #[test]
    fn test_multi_token_manager_report_quota_exhausted() {
        let config = Config::default();
        let cred1 = KiroCredentials::default();
        let cred2 = KiroCredentials::default();

        let manager =
            MultiTokenManager::new(config, vec![cred1, cred2], None, None, false).unwrap();

        // 凭据会自动分配 ID（从 1 开始）
        assert_eq!(manager.available_count(), 2);
        assert!(manager.report_quota_exhausted(1));
        assert_eq!(manager.available_count(), 1);

        // 再禁用第二个后，无可用凭据
        assert!(!manager.report_quota_exhausted(2));
        assert_eq!(manager.available_count(), 0);
    }

    #[tokio::test]
    async fn test_multi_token_manager_quota_disabled_is_not_auto_recovered() {
        let config = Config::default();
        let cred1 = KiroCredentials::default();
        let cred2 = KiroCredentials::default();

        let manager =
            MultiTokenManager::new(config, vec![cred1, cred2], None, None, false).unwrap();

        manager.report_quota_exhausted(1);
        manager.report_quota_exhausted(2);
        assert_eq!(manager.available_count(), 0);

        let err = manager
            .acquire_context(None)
            .await
            .err()
            .unwrap()
            .to_string();
        assert!(
            err.contains("所有凭据均已禁用"),
            "错误应提示所有凭据禁用，实际: {}",
            err
        );
        assert_eq!(manager.available_count(), 0);
    }

    // ============ 凭据级 Region 优先级测试 ============

    #[test]
    fn test_credential_region_priority_uses_credential_auth_region() {
        // 凭据配置了 auth_region 时，应使用凭据的 auth_region
        let mut config = Config::default();
        config.region = "us-west-2".to_string();

        let mut credentials = KiroCredentials::default();
        credentials.auth_region = Some("eu-west-1".to_string());

        let region = credentials.effective_auth_region(&config);
        assert_eq!(region, "eu-west-1");
    }

    #[test]
    fn test_credential_region_priority_fallback_to_credential_region() {
        // 凭据未配置 auth_region 但配置了 region 时，应回退到凭据.region
        let mut config = Config::default();
        config.region = "us-west-2".to_string();

        let mut credentials = KiroCredentials::default();
        credentials.region = Some("eu-central-1".to_string());

        let region = credentials.effective_auth_region(&config);
        assert_eq!(region, "eu-central-1");
    }

    #[test]
    fn test_credential_region_priority_fallback_to_config() {
        // 凭据未配置 auth_region 和 region 时，应回退到 config
        let mut config = Config::default();
        config.region = "us-west-2".to_string();

        let credentials = KiroCredentials::default();
        assert!(credentials.auth_region.is_none());
        assert!(credentials.region.is_none());

        let region = credentials.effective_auth_region(&config);
        assert_eq!(region, "us-west-2");
    }

    #[test]
    fn test_multiple_credentials_use_respective_regions() {
        // 多凭据场景下，不同凭据使用各自的 auth_region
        let mut config = Config::default();
        config.region = "ap-northeast-1".to_string();

        let mut cred1 = KiroCredentials::default();
        cred1.auth_region = Some("us-east-1".to_string());

        let mut cred2 = KiroCredentials::default();
        cred2.region = Some("eu-west-1".to_string());

        let cred3 = KiroCredentials::default(); // 无 region，使用 config

        assert_eq!(cred1.effective_auth_region(&config), "us-east-1");
        assert_eq!(cred2.effective_auth_region(&config), "eu-west-1");
        assert_eq!(cred3.effective_auth_region(&config), "ap-northeast-1");
    }

    #[test]
    fn test_idc_oidc_endpoint_uses_credential_auth_region() {
        // 验证 IdC OIDC endpoint URL 使用凭据 auth_region
        let mut config = Config::default();
        config.region = "us-west-2".to_string();

        let mut credentials = KiroCredentials::default();
        credentials.auth_region = Some("eu-central-1".to_string());

        let region = credentials.effective_auth_region(&config);
        let refresh_url = format!("https://oidc.{}.amazonaws.com/token", region);

        assert_eq!(refresh_url, "https://oidc.eu-central-1.amazonaws.com/token");
    }

    #[test]
    fn test_social_refresh_endpoint_uses_credential_auth_region() {
        // 验证 Social refresh endpoint URL 使用凭据 auth_region
        let mut config = Config::default();
        config.region = "us-west-2".to_string();

        let mut credentials = KiroCredentials::default();
        credentials.auth_region = Some("ap-southeast-1".to_string());

        let region = credentials.effective_auth_region(&config);
        let refresh_url = format!("https://prod.{}.auth.desktop.kiro.dev/refreshToken", region);

        assert_eq!(
            refresh_url,
            "https://prod.ap-southeast-1.auth.desktop.kiro.dev/refreshToken"
        );
    }

    #[test]
    fn test_api_call_uses_effective_api_region() {
        // 验证 API 调用使用 effective_api_region
        let mut config = Config::default();
        config.region = "us-west-2".to_string();

        let mut credentials = KiroCredentials::default();
        credentials.region = Some("eu-west-1".to_string());

        // 凭据.region 不参与 api_region 回退链
        let api_region = credentials.effective_api_region(&config);
        let api_host = format!("q.{}.amazonaws.com", api_region);

        assert_eq!(api_host, "q.us-west-2.amazonaws.com");
    }

    #[test]
    fn test_api_call_uses_credential_api_region() {
        // 凭据配置了 api_region 时，API 调用应使用凭据的 api_region
        let mut config = Config::default();
        config.region = "us-west-2".to_string();

        let mut credentials = KiroCredentials::default();
        credentials.api_region = Some("eu-central-1".to_string());

        let api_region = credentials.effective_api_region(&config);
        let api_host = format!("q.{}.amazonaws.com", api_region);

        assert_eq!(api_host, "q.eu-central-1.amazonaws.com");
    }

    #[test]
    fn test_credential_region_empty_string_treated_as_set() {
        // 空字符串 auth_region 被视为已设置（虽然不推荐，但行为应一致）
        let mut config = Config::default();
        config.region = "us-west-2".to_string();

        let mut credentials = KiroCredentials::default();
        credentials.auth_region = Some("".to_string());

        let region = credentials.effective_auth_region(&config);
        // 空字符串被视为已设置，不会回退到 config
        assert_eq!(region, "");
    }

    #[test]
    fn test_auth_and_api_region_independent() {
        // auth_region 和 api_region 互不影响
        let mut config = Config::default();
        config.region = "default".to_string();

        let mut credentials = KiroCredentials::default();
        credentials.auth_region = Some("auth-only".to_string());
        credentials.api_region = Some("api-only".to_string());

        assert_eq!(credentials.effective_auth_region(&config), "auth-only");
        assert_eq!(credentials.effective_api_region(&config), "api-only");
    }

    // ============ API Key 认证方式测试 ============

    #[tokio::test]
    async fn test_api_key_credential_acquire_context_no_refresh() {
        let config = Config::default();
        let mut cred = KiroCredentials::default();
        cred.auth_method = Some("api_key".to_string());
        cred.access_token = Some("ksk_testkey12345678901234567890".to_string());

        let manager = MultiTokenManager::new(config, vec![cred], None, None, false).unwrap();
        let ctx = manager.acquire_context(None).await.unwrap();
        assert_eq!(ctx.token, "ksk_testkey12345678901234567890");
        assert_eq!(ctx.id, 1);
    }

    #[tokio::test]
    async fn test_api_key_credential_missing_access_token_fails() {
        let config = Config::default();
        let mut cred = KiroCredentials::default();
        cred.auth_method = Some("api_key".to_string());
        cred.access_token = None;

        let manager = MultiTokenManager::new(config, vec![cred], None, None, false).unwrap();
        let result = manager.acquire_context(None).await;
        assert!(result.is_err());
        let err = result.err().unwrap().to_string();
        // try_ensure_token 会报 access_token 缺失；acquire_context 也可能汇总为“所有凭据均无法获取”
        assert!(
            err.contains("access_token") || err.contains("所有凭据"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn test_api_key_credential_empty_access_token_fails() {
        let config = Config::default();
        let mut cred = KiroCredentials::default();
        cred.auth_method = Some("api_key".to_string());
        cred.access_token = Some("".to_string());

        let manager = MultiTokenManager::new(config, vec![cred], None, None, false).unwrap();
        let result = manager.acquire_context(None).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_api_key_mixed_with_oauth_credentials() {
        let config = Config::default();
        let mut api_key_cred = KiroCredentials::default();
        api_key_cred.auth_method = Some("api_key".to_string());
        api_key_cred.access_token = Some("ksk_apikey12345678901234567890".to_string());

        let mut oauth_cred = KiroCredentials::default();
        oauth_cred.auth_method = Some("social".to_string());
        oauth_cred.access_token = Some("oauth_token_abc".to_string());
        oauth_cred.expires_at = Some((Utc::now() + Duration::hours(1)).to_rfc3339());

        let manager =
            MultiTokenManager::new(config, vec![api_key_cred, oauth_cred], None, None, false)
                .unwrap();

        let ctx = manager.acquire_context(None).await.unwrap();
        assert!(
            ctx.token == "ksk_apikey12345678901234567890" || ctx.token == "oauth_token_abc"
        );
    }

    #[tokio::test]
    async fn test_add_api_key_credential_success() {
        let config = Config::default();
        let manager = MultiTokenManager::new(config, vec![], None, None, true).unwrap();

        let mut new_cred = KiroCredentials::default();
        new_cred.auth_method = Some("api_key".to_string());
        new_cred.access_token = Some("ksk_newkey12345678901234567890".to_string());

        let result = manager.add_credential(new_cred).await;
        assert!(result.is_ok());
        let id = result.unwrap();
        assert_eq!(id, 1);
        assert_eq!(manager.total_count(), 1);
    }

    #[tokio::test]
    async fn test_add_api_key_credential_invalid_format() {
        let config = Config::default();
        let manager = MultiTokenManager::new(config, vec![], None, None, true).unwrap();

        let mut new_cred = KiroCredentials::default();
        new_cred.auth_method = Some("api_key".to_string());
        new_cred.access_token = Some("invalid_key_123".to_string());

        let result = manager.add_credential(new_cred).await;
        assert!(result.is_err());
        assert!(result.err().unwrap().to_string().contains("ksk_"));
    }

    #[tokio::test]
    async fn test_add_api_key_credential_empty_access_token() {
        let config = Config::default();
        let manager = MultiTokenManager::new(config, vec![], None, None, true).unwrap();

        let mut new_cred = KiroCredentials::default();
        new_cred.auth_method = Some("api_key".to_string());
        new_cred.access_token = None;

        let result = manager.add_credential(new_cred).await;
        assert!(result.is_err());
        assert!(result.err().unwrap().to_string().contains("accessToken"));
    }

    #[tokio::test]
    async fn test_add_api_key_credential_reject_duplicate() {
        let config = Config::default();
        let mut existing = KiroCredentials::default();
        existing.auth_method = Some("api_key".to_string());
        existing.access_token = Some("ksk_existingkey1234567890abcdef".to_string());

        let manager = MultiTokenManager::new(config, vec![existing], None, None, true).unwrap();

        let mut duplicate = KiroCredentials::default();
        duplicate.auth_method = Some("api_key".to_string());
        duplicate.access_token = Some("ksk_existingkey1234567890abcdef".to_string());

        let result = manager.add_credential(duplicate).await;
        assert!(result.is_err());
        assert!(result.err().unwrap().to_string().contains("已存在"));
    }

    #[tokio::test]
    async fn test_add_api_key_no_refresh_token_required() {
        let config = Config::default();
        let manager = MultiTokenManager::new(config, vec![], None, None, true).unwrap();

        let mut new_cred = KiroCredentials::default();
        new_cred.auth_method = Some("api_key".to_string());
        new_cred.access_token = Some("ksk_validkey123456789012345678".to_string());
        new_cred.refresh_token = None;

        let result = manager.add_credential(new_cred).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_force_refresh_api_key_is_noop() {
        let config = Config::default();
        let mut cred = KiroCredentials::default();
        cred.auth_method = Some("api_key".to_string());
        cred.access_token = Some("ksk_testkey12345678901234567890".to_string());

        let manager = MultiTokenManager::new(config, vec![cred], None, None, false).unwrap();

        let result = manager.force_refresh_token(1).await;
        assert!(result.is_ok());

        let ctx = manager.acquire_context(None).await.unwrap();
        assert_eq!(ctx.token, "ksk_testkey12345678901234567890");
    }

    #[tokio::test]
    async fn test_api_key_self_healing_skips_refresh() {
        let config = Config::default();
        let mut cred = KiroCredentials::default();
        cred.auth_method = Some("api_key".to_string());
        cred.access_token = Some("ksk_testkey12345678901234567890".to_string());

        let manager = MultiTokenManager::new(config, vec![cred], None, None, false).unwrap();

        for _ in 0..MAX_FAILURES_PER_CREDENTIAL {
            manager.report_failure(1);
        }
        assert_eq!(manager.available_count(), 0);

        let ctx = manager.acquire_context(None).await.unwrap();
        assert_eq!(ctx.token, "ksk_testkey12345678901234567890");
    }

    #[test]
    fn test_snapshot_api_key_uses_access_token_hash() {
        let config = Config::default();
        let mut cred = KiroCredentials::default();
        cred.auth_method = Some("api_key".to_string());
        cred.access_token = Some("ksk_testkey12345678901234567890".to_string());

        let manager = MultiTokenManager::new(config, vec![cred], None, None, false).unwrap();
        let snapshot = manager.snapshot();

        assert!(snapshot.entries[0].refresh_token_hash.is_some());
        let expected_hash = sha256_hex("ksk_testkey12345678901234567890");
        assert_eq!(
            snapshot.entries[0].refresh_token_hash.as_deref(),
            Some(expected_hash.as_str())
        );
    }

    #[tokio::test]
    async fn test_update_api_key_credential_access_token() {
        let config = Config::default();
        let mut cred = KiroCredentials::default();
        cred.auth_method = Some("api_key".to_string());
        cred.access_token = Some("ksk_oldkey1234567890123456789012".to_string());

        let manager = MultiTokenManager::new(config, vec![cred], None, None, true).unwrap();

        let update = crate::admin::types::UpdateCredentialRequest {
            access_token: Some("ksk_newkey1234567890123456789012".to_string()),
            ..Default::default()
        };

        let result = manager.update_credential(1, update).await;
        assert!(result.is_ok());

        let ctx = manager.acquire_context(None).await.unwrap();
        assert_eq!(ctx.token, "ksk_newkey1234567890123456789012");
    }

    #[tokio::test]
    async fn test_api_key_full_lifecycle() {
        let config = Config::default();
        let manager = MultiTokenManager::new(config, vec![], None, None, true).unwrap();

        let mut cred = KiroCredentials::default();
        cred.auth_method = Some("api_key".to_string());
        cred.access_token = Some("ksk_lifecycle_test_key_1234567".to_string());
        let id = manager.add_credential(cred).await.unwrap();
        assert_eq!(id, 1);

        let ctx = manager.acquire_context(None).await.unwrap();
        assert_eq!(ctx.token, "ksk_lifecycle_test_key_1234567");
        assert_eq!(ctx.id, 1);

        for _ in 0..MAX_FAILURES_PER_CREDENTIAL {
            manager.report_failure(1);
        }
        assert_eq!(manager.available_count(), 0);
        let ctx = manager.acquire_context(None).await.unwrap();
        assert_eq!(ctx.token, "ksk_lifecycle_test_key_1234567");

        let snapshot = manager.snapshot();
        assert_eq!(snapshot.entries.len(), 1);
        assert_eq!(snapshot.entries[0].auth_method.as_deref(), Some("api_key"));
        assert!(snapshot.entries[0].refresh_token_hash.is_some());

        assert!(manager.force_refresh_token(1).await.is_ok());
        let ctx = manager.acquire_context(None).await.unwrap();
        assert_eq!(ctx.token, "ksk_lifecycle_test_key_1234567");

        let update = crate::admin::types::UpdateCredentialRequest {
            access_token: Some("ksk_updated_key_12345678901234".to_string()),
            ..Default::default()
        };
        manager.update_credential(1, update).await.unwrap();
        let ctx = manager.acquire_context(None).await.unwrap();
        assert_eq!(ctx.token, "ksk_updated_key_12345678901234");
    }
}
