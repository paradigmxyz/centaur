//! Token requests for each `broker_credentials.grant`.

use std::{collections::HashMap, sync::LazyLock, time::Duration};

use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::Utc;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use tracing::warn;
use url::{Url, form_urlencoded::byte_serialize};

use crate::client::{
    RefreshError, RequestBody, ResponseFormat, TokenClient, TokenRequest, TokenResponse,
};

const GITHUB_ACCEPT: &str = "application/vnd.github+json";
const GITHUB_API_VERSION_HEADER: &str = "x-github-api-version";
const GITHUB_API_VERSION: &str = "2022-11-28";
/// GitHub recommends backdating `iat` by 60 seconds to allow for clock drift
/// and caps JWT lifetime at 10 minutes.
const GITHUB_JWT_IAT_SKEW_SECONDS: i64 = 60;
const GITHUB_JWT_TTL_SECONDS: i64 = 540;
const MAX_PRIVATE_KEY_BYTES: usize = 16 * 1024;

fn is_valid_github_app_endpoint(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("https://api.github.com/app/installations/") else {
        return false;
    };
    let Some(installation_id) = rest.strip_suffix("/access_tokens") else {
        return false;
    };
    !installation_id.is_empty() && installation_id.bytes().all(|b| b.is_ascii_digit())
}

#[cfg(not(test))]
fn github_app_endpoint_allowed(value: &str) -> bool {
    is_valid_github_app_endpoint(value)
}

#[cfg(test)]
fn github_app_endpoint_allowed(value: &str) -> bool {
    is_valid_github_app_endpoint(value)
        || (value.starts_with("http://127.0.0.1:") && value.ends_with("/access_tokens"))
}

/// A locked credential with its secrets decrypted. Flow-minted credentials
/// carry their OAuth app's provider and client credentials.
pub(crate) struct Credential {
    pub oid: String,
    pub grant: String,
    pub token_endpoint: String,
    pub provider: Option<String>,
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    pub refresh_token: Option<String>,
    pub username: Option<String>,
    pub password: Option<String>,
    pub api_key: Option<String>,
    pub private_key: Option<String>,
    pub token_endpoint_headers: Vec<(String, String)>,
    pub scopes: Vec<String>,
    /// The RFC 8707 resource indicator a custom OAuth app is bound to.
    pub resource: Option<String>,
    pub timeout: Duration,
}

impl Credential {
    pub fn provider_label(&self) -> String {
        provider_label(self.provider.as_deref(), &self.token_endpoint)
    }
}

/// The `provider` metrics label: the OAuth app's provider, or for credentials
/// without one, the token endpoint's host.
pub(crate) fn provider_label(provider: Option<&str>, token_endpoint: &str) -> String {
    provider
        .map(str::to_owned)
        .or_else(|| {
            Url::parse(token_endpoint)
                .ok()?
                .host_str()
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "unknown".to_owned())
}

pub(crate) enum Outcome {
    Refreshed {
        token: TokenResponse,
        /// Drop the stored refresh token: the endpoint rejected it and the
        /// fallback grant that succeeded did not issue a new one.
        clear_refresh_token: bool,
    },
    Dead(&'static str),
}

/// How a Console OAuth provider refreshes: whether the refresh re-requests the
/// granted scopes, and how the client authenticates. `providers.json` lists
/// every provider the Console supports.
#[derive(Clone, Copy, Deserialize)]
struct Provider {
    refresh_scopes: bool,
    token_endpoint_auth_method: ClientAuthentication,
}

#[derive(Clone, Copy, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum ClientAuthentication {
    ClientSecretPost,
    ClientSecretBasic,
}

static PROVIDERS: LazyLock<HashMap<String, Provider>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../providers.json")).expect("valid providers.json")
});

/// Standalone credentials re-request their scopes and post their client.
const STANDALONE: Provider = Provider {
    refresh_scopes: true,
    token_endpoint_auth_method: ClientAuthentication::ClientSecretPost,
};

fn provider(key: Option<&str>) -> Result<Provider, RefreshError> {
    match key {
        None => Ok(STANDALONE),
        Some(key) => PROVIDERS
            .get(key)
            .copied()
            .ok_or_else(|| RefreshError::config("unknown_provider")),
    }
}

pub(crate) async fn refresh(
    credential: &Credential,
    client: &TokenClient,
) -> Result<Outcome, RefreshError> {
    match credential.grant.as_str() {
        "client_credentials" => {
            required(&credential.client_secret, "client_secret")?;
            let form = oauth_form(credential, "client_credentials", vec![])?;
            refreshed(post(credential, client, &credential.token_endpoint, form, false).await?)
        }
        "password" => {
            refresh_with_fallback(
                credential,
                client,
                || refresh_token_request(credential).map(|(url, form)| (url.to_owned(), form)),
                || {
                    let (Some(username), Some(password)) =
                        (present(&credential.username), present(&credential.password))
                    else {
                        return Ok(None);
                    };
                    let form = oauth_form(
                        credential,
                        "password",
                        vec![
                            ("username", username.to_owned()),
                            ("password", password.to_owned()),
                        ],
                    )?;
                    Ok(Some((credential.token_endpoint.as_str(), form)))
                },
                "password_grant_missing_initial_values",
                false,
            )
            .await
        }
        "preqin" => {
            refresh_with_fallback(
                credential,
                client,
                || {
                    let refresh_token = required(&credential.refresh_token, "refresh_token")?;
                    // Console pins Preqin's token endpoint; its refresh
                    // endpoint is the sibling `refresh_token`.
                    let url = Url::parse(&credential.token_endpoint)
                        .and_then(|url| url.join("refresh_token"))
                        .map_err(|_| RefreshError::config("invalid_token_endpoint"))?;
                    Ok((url.into(), vec![("refresh_token", refresh_token)]))
                },
                || {
                    let (Some(username), Some(api_key)) =
                        (present(&credential.username), present(&credential.api_key))
                    else {
                        return Ok(None);
                    };
                    Ok(Some((
                        credential.token_endpoint.as_str(),
                        vec![
                            ("username", username.to_owned()),
                            ("apikey", api_key.to_owned()),
                        ],
                    )))
                },
                "preqin_missing_initial_values",
                true,
            )
            .await
        }
        "github_app" => {
            if !github_app_endpoint_allowed(&credential.token_endpoint) {
                return Err(RefreshError::config("invalid_token_endpoint"));
            }
            let app_id = required(&credential.client_id, "client_id")?;
            let private_key = required(&credential.private_key, "private_key")?;
            let jwt = github_app_jwt(&app_id, &private_key, Utc::now().timestamp())?;
            let mut headers = HeaderMap::new();
            headers.insert(ACCEPT, HeaderValue::from_static(GITHUB_ACCEPT));
            headers.insert(
                HeaderName::from_static(GITHUB_API_VERSION_HEADER),
                HeaderValue::from_static(GITHUB_API_VERSION),
            );
            insert_credential_headers(&mut headers, &credential.token_endpoint_headers)?;
            headers.insert(
                AUTHORIZATION,
                HeaderValue::try_from(format!("Bearer {jwt}"))
                    .map_err(|_| RefreshError::config("invalid_github_app_jwt"))?,
            );
            let token = client
                .post(TokenRequest {
                    provider: &credential.provider_label(),
                    url: &credential.token_endpoint,
                    body: RequestBody::Empty,
                    headers,
                    strict_4xx: true,
                    response_format: ResponseFormat::GitHubApp,
                    timeout: credential.timeout,
                })
                .await?;
            refreshed(token)
        }
        "gcp_workload_identity" => {
            let service_account = required(&credential.client_id, "client_id")?;
            let scopes = if credential.scopes.is_empty() {
                vec!["https://www.googleapis.com/auth/cloud-platform".to_owned()]
            } else {
                credential.scopes.clone()
            };
            let token = client
                .gcp_workload_identity_token(
                    &credential.provider_label(),
                    &service_account,
                    &scopes,
                    credential.timeout,
                )
                .await?;
            refreshed(token)
        }
        _ => {
            if present(&credential.refresh_token).is_none() {
                return Ok(Outcome::Dead("missing_initial_refresh_token"));
            }
            let (url, form) = refresh_token_request(credential)?;
            refreshed(post(credential, client, url, form, false).await?)
        }
    }
}

type Form = Vec<(&'static str, String)>;

/// Uses the stored refresh token when there is one. When the endpoint rejects
/// it, falls back to the grant's initial values, which are also used when no
/// refresh token is stored. Preqin's endpoints use multipart forms and treat a
/// bare 4xx as a rejection.
async fn refresh_with_fallback<'a>(
    credential: &'a Credential,
    client: &TokenClient,
    refresh_request: impl FnOnce() -> Result<(String, Form), RefreshError>,
    initial_request: impl FnOnce() -> Result<Option<(&'a str, Form)>, RefreshError>,
    missing_initial_values: &'static str,
    preqin: bool,
) -> Result<Outcome, RefreshError> {
    let mut stale_refresh_token = false;
    if present(&credential.refresh_token).is_some() {
        let (url, form) = refresh_request()?;
        match post(credential, client, &url, form, preqin).await {
            Ok(token) => return refreshed(token),
            Err(error) if error.retryable => return Err(error),
            Err(error) => {
                warn!(
                    credential_id = %credential.oid,
                    grant = %credential.grant,
                    reason = error.reason(),
                    "stored refresh token was rejected; falling back to the initial grant"
                );
                stale_refresh_token = true;
            }
        }
    }
    let Some((url, form)) = initial_request()? else {
        return Ok(Outcome::Dead(missing_initial_values));
    };
    let token = post(credential, client, url, form, preqin).await?;
    Ok(Outcome::Refreshed {
        clear_refresh_token: stale_refresh_token && token.refresh_token.is_none(),
        token,
    })
}

fn refreshed(token: TokenResponse) -> Result<Outcome, RefreshError> {
    Ok(Outcome::Refreshed {
        token,
        clear_refresh_token: false,
    })
}

fn refresh_token_request(credential: &Credential) -> Result<(&str, Form), RefreshError> {
    let refresh_token = required(&credential.refresh_token, "refresh_token")?;
    let form = oauth_form(
        credential,
        "refresh_token",
        vec![("refresh_token", refresh_token)],
    )?;
    Ok((credential.token_endpoint.as_str(), form))
}

/// An RFC 6749 token request form with the client credentials and scopes.
fn oauth_form(
    credential: &Credential,
    grant_type: &str,
    fields: Form,
) -> Result<Form, RefreshError> {
    let mut form = vec![("grant_type", grant_type.to_owned())];
    form.extend(fields);
    form.push(("client_id", required(&credential.client_id, "client_id")?));
    if let Some(secret) = present(&credential.client_secret) {
        form.push(("client_secret", secret.to_owned()));
    }
    if provider(credential.provider.as_deref())?.refresh_scopes && !credential.scopes.is_empty() {
        form.push(("scope", credential.scopes.join(" ")));
    }
    if let Some(resource) = present(&credential.resource) {
        form.push(("resource", resource.to_owned()));
    }
    Ok(form)
}

#[derive(Serialize)]
struct GitHubAppClaims<'a> {
    iat: i64,
    exp: i64,
    iss: &'a str,
}

fn github_app_jwt(app_id: &str, private_key_pem: &str, now: i64) -> Result<String, RefreshError> {
    if private_key_pem.len() > MAX_PRIVATE_KEY_BYTES {
        return Err(RefreshError::config("invalid_private_key"));
    }
    let key = EncodingKey::from_rsa_pem(private_key_pem.as_bytes())
        .map_err(|_| RefreshError::config("invalid_private_key"))?;
    let claims = GitHubAppClaims {
        iat: now - GITHUB_JWT_IAT_SKEW_SECONDS,
        exp: now + GITHUB_JWT_TTL_SECONDS,
        iss: app_id.trim(),
    };
    jsonwebtoken::encode(&Header::new(Algorithm::RS256), &claims, &key)
        .map_err(|_| RefreshError::config("invalid_private_key"))
}

fn insert_credential_headers(
    headers: &mut HeaderMap,
    credential_headers: &[(String, String)],
) -> Result<(), RefreshError> {
    for (name, value) in credential_headers {
        headers.insert(
            HeaderName::try_from(name.as_str())
                .map_err(|_| RefreshError::config("invalid_token_endpoint_header"))?,
            HeaderValue::try_from(value.as_str())
                .map_err(|_| RefreshError::config("invalid_token_endpoint_header"))?,
        );
    }
    Ok(())
}

async fn post(
    credential: &Credential,
    client: &TokenClient,
    url: &str,
    mut form: Form,
    preqin: bool,
) -> Result<TokenResponse, RefreshError> {
    let mut headers = HeaderMap::new();
    insert_credential_headers(&mut headers, &credential.token_endpoint_headers)?;
    if provider(credential.provider.as_deref())?.token_endpoint_auth_method
        == ClientAuthentication::ClientSecretBasic
    {
        let client_id = required(&credential.client_id, "client_id")?;
        let client_secret = required(&credential.client_secret, "client_secret")?;
        let encode = |value: &str| byte_serialize(value.as_bytes()).collect::<String>();
        let basic = STANDARD.encode(format!("{}:{}", encode(&client_id), encode(&client_secret)));
        headers.insert(
            AUTHORIZATION,
            HeaderValue::try_from(format!("Basic {basic}"))
                .map_err(|_| RefreshError::config("invalid_client_credentials"))?,
        );
        form.retain(|(name, _)| !matches!(*name, "client_id" | "client_secret"));
    }
    client
        .post(TokenRequest {
            provider: &credential.provider_label(),
            url,
            body: if preqin {
                RequestBody::Multipart(form)
            } else {
                RequestBody::Form(form)
            },
            headers,
            strict_4xx: preqin,
            response_format: ResponseFormat::OAuth,
            timeout: credential.timeout,
        })
        .await
}

fn present(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|value| !value.trim().is_empty())
}

fn required(value: &Option<String>, name: &'static str) -> Result<String, RefreshError> {
    present(value)
        .map(str::to_owned)
        .ok_or_else(|| RefreshError::config(&format!("missing_{name}")))
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{Arc, Mutex},
        time::Duration,
    };

    use axum::{
        Router,
        extract::State,
        http::{HeaderMap, StatusCode},
        routing::post,
    };
    use chrono::{TimeDelta, Utc};
    use jsonwebtoken::{Algorithm, DecodingKey, Validation};
    use serde::Deserialize;

    use super::{Credential, Outcome, github_app_jwt, oauth_form, provider_label, refresh};
    use crate::client::TokenClient;

    const TEST_PKCS1_BODY: &str = "MIIEpAIBAAKCAQEA0E67AdZeYByzIlm6LttNAlgz0y/OSKG1vrQw+0+HDP0iEJXhF8Qv8a92H6N11/sc4GcQ5H4W30pEGl1tA7SEf88X1UPG3mgWMNct/JIpEQLRaqR5fiMvKjVEnB7U+OK6Hbwz8JHZ6LIoFQmcPCRitoCa26pmO9SmcxklLWxumFpdGSRqeJ5VMwq5BPEWhCdLJj+JHZ4MrzhKDY9Hymzl/dulrsFRMkbhdPWi4gL2dXkF/jqx7O55+cXnPe3n1hwQl+EuCwT5wWct5rTxMncmKVawVPigU5oLVs3cRfl4zADxOKIONqT7juFA3Q9CSnYqc9TEdq9RX9tLzep4Z78XRwIDAQABAoIBAB7GItaIpvSoCMbgXqMhfuUDxtRCUcVlLoZ39GyMOTVwCCJPIivyreqUs2zFJ1m7HW8BivtWrWZbgGgsuTg86P5AyBKXqr+cvPqGL6MKrMp4khuhJNm/tO4VZIdz/p6uUDSoYzv9MCYye71v6AbykSrJIRemuufH6LdEVbu6MzSKkLf3Bazw/P8NagX1BX8WQZQ36IIV7E7aJhSNcRKLs3SX5IyiCFyTE4HfhLGueaLt2kjujEMvwMUfuz0ZZwBoBPf62CHAlcBVgTwFVSacNf4AKX+x+V00Q2FChbEFNZ01DF+77A8rmGCHhdSCbEmpOlfDRIHQmYjkGDKkxfastCECgYEA8xyM7Y1LRMgflfN0dAxmDtccm9sdX4Lar5QQ2m96l8H6fS2h+SnzY+1BwZrVh2oSGTXS2QYH0r9qnqYWfYbe0YzabzVd+KF5flxctjajMts/XA85XR4deF1SQXk8rYlT/C6xDBtV6KD+0aEzWPobl7yYDH7GbmT0tZ6clCGlDX8CgYEA21nUNKGJeyG4Lvu5kZh+vuoKUU/ey5zVMnAX89VmYXmcEIj8hX6jIMAnMyjzflfUW5ocuUknl9DzQXwq3B2pgvFvw/LFbKljMzps7dS2X6dndUY8q3XaeflhMQxvn3akCACt6CpxMc8OolEO0LjBROaTmJS6NZg7wAwqSUrX6jkCgYAukNRpl/vH0/FA3p36sHlH9GoVbFXm+oB6ywijXmED+nLJUVlKCYAGLua+d7LYujd3PrkBOsd61ZFNjBCYwKGjT7BzRqyWOA+2ZWiYukRuNFKhhoT9UgxhBrb/tYIq1zgQAL2GzSGaamQEsTTNoTJx0Pzqv8mwUYQR2ayyLvOXbwKBgQDD1A2ksza3LCJwJ6HDPz6gmPd/ImxIoYqgzfxEXxdZHKXdCT9Quv9OBN66SOwhtq3K3eqY7JuhaRVTOFRXUU/9rCjY6kuhOBRtLtMC/W2YNi8iPwN5G+1iCebgUDbzSYsl7d1UsVd/XVi2RuGQK/G33paUmOspX/CwAuxZpKzg2QKBgQC66Rbux+mA36k0tcU83irA6rzn0qABT0jOAVDvcF95q9lkqqKY8eBh8hPYyo48+4mLaBpPVB98bWg6lGl6msIioQnpUcyh74s/bqPrwmZf61WgJWysssoltKnwmYqdb+LpbbO4gCuYoYL/ANqhqm4PH0nqGWmSaR6dkOGWbLdwrQ==";
    const TEST_PKCS8_BODY: &str = "MIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQDQTrsB1l5gHLMiWbou200CWDPTL85IobW+tDD7T4cM/SIQleEXxC/xr3Yfo3XX+xzgZxDkfhbfSkQaXW0DtIR/zxfVQ8beaBYw1y38kikRAtFqpHl+Iy8qNUScHtT44rodvDPwkdnosigVCZw8JGK2gJrbqmY71KZzGSUtbG6YWl0ZJGp4nlUzCrkE8RaEJ0smP4kdngyvOEoNj0fKbOX926WuwVEyRuF09aLiAvZ1eQX+OrHs7nn5xec97efWHBCX4S4LBPnBZy3mtPEydyYpVrBU+KBTmgtWzdxF+XjMAPE4og42pPuO4UDdD0JKdipz1MR2r1Ff20vN6nhnvxdHAgMBAAECggEAHsYi1oim9KgIxuBeoyF+5QPG1EJRxWUuhnf0bIw5NXAIIk8iK/Kt6pSzbMUnWbsdbwGK+1atZluAaCy5ODzo/kDIEpeqv5y8+oYvowqsyniSG6Ek2b+07hVkh3P+nq5QNKhjO/0wJjJ7vW/oBvKRKskhF6a658fot0RVu7ozNIqQt/cFrPD8/w1qBfUFfxZBlDfoghXsTtomFI1xEouzdJfkjKIIXJMTgd+Esa55ou3aSO6MQy/AxR+7PRlnAGgE9/rYIcCVwFWBPAVVJpw1/gApf7H5XTRDYUKFsQU1nTUMX7vsDyuYYIeF1IJsSak6V8NEgdCZiOQYMqTF9qy0IQKBgQDzHIztjUtEyB+V83R0DGYO1xyb2x1fgtqvlBDab3qXwfp9LaH5KfNj7UHBmtWHahIZNdLZBgfSv2qephZ9ht7RjNpvNV34oXl+XFy2NqMy2z9cDzldHh14XVJBeTytiVP8LrEMG1XooP7RoTNY+huXvJgMfsZuZPS1npyUIaUNfwKBgQDbWdQ0oYl7Ibgu+7mRmH6+6gpRT97LnNUycBfz1WZheZwQiPyFfqMgwCczKPN+V9Rbmhy5SSeX0PNBfCrcHamC8W/D8sVsqWMzOmzt1LZfp2d1Rjyrddp5+WExDG+fdqQIAK3oKnExzw6iUQ7QuMFE5pOYlLo1mDvADCpJStfqOQKBgC6Q1GmX+8fT8UDenfqweUf0ahVsVeb6gHrLCKNeYQP6cslRWUoJgAYu5r53sti6N3c+uQE6x3rVkU2MEJjAoaNPsHNGrJY4D7ZlaJi6RG40UqGGhP1SDGEGtv+1girXOBAAvYbNIZpqZASxNM2hMnHQ/Oq/ybBRhBHZrLIu85dvAoGBAMPUDaSzNrcsInAnocM/PqCY938ibEihiqDN/ERfF1kcpd0JP1C6/04E3rpI7CG2rcrd6pjsm6FpFVM4VFdRT/2sKNjqS6E4FG0u0wL9bZg2LyI/A3kb7WIJ5uBQNvNJiyXt3VSxV39dWLZG4ZAr8bfelpSY6ylf8LAC7FmkrODZAoGBALrpFu7H6YDfqTS1xTzeKsDqvOfSoAFPSM4BUO9wX3mr2WSqopjx4GHyE9jKjjz7iYtoGk9UH3xtaDqUaXqawiKhCelRzKHviz9uo+vCZl/rVaAlbKyyyiW0qfCZip1v4ults7iAK5ihgv8A2qGqbg8fSeoZaZJpHp2Q4ZZst3Ct";
    const TEST_PUB_BODY: &str = "MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEA0E67AdZeYByzIlm6LttNAlgz0y/OSKG1vrQw+0+HDP0iEJXhF8Qv8a92H6N11/sc4GcQ5H4W30pEGl1tA7SEf88X1UPG3mgWMNct/JIpEQLRaqR5fiMvKjVEnB7U+OK6Hbwz8JHZ6LIoFQmcPCRitoCa26pmO9SmcxklLWxumFpdGSRqeJ5VMwq5BPEWhCdLJj+JHZ4MrzhKDY9Hymzl/dulrsFRMkbhdPWi4gL2dXkF/jqx7O55+cXnPe3n1hwQl+EuCwT5wWct5rTxMncmKVawVPigU5oLVs3cRfl4zADxOKIONqT7juFA3Q9CSnYqc9TEdq9RX9tLzep4Z78XRwIDAQAB";

    fn wrap_pem(label: &str, body: &str) -> String {
        let mut out = format!("-----BEGIN {label}-----\n");
        for chunk in body.as_bytes().chunks(64) {
            out.push_str(std::str::from_utf8(chunk).unwrap());
            out.push('\n');
        }
        out.push_str(&format!("-----END {label}-----\n"));
        out
    }

    #[derive(Debug, Deserialize)]
    struct DecodedGitHubClaims {
        iat: i64,
        exp: i64,
        iss: String,
    }

    fn credential(provider: Option<&str>) -> Credential {
        Credential {
            oid: "bcr_test".into(),
            grant: "refresh_token".into(),
            token_endpoint: "https://idp.example/token".into(),
            provider: provider.map(str::to_owned),
            client_id: Some("cid".into()),
            client_secret: None,
            refresh_token: Some("RT".into()),
            username: None,
            password: None,
            api_key: None,
            private_key: None,
            token_endpoint_headers: vec![],
            scopes: vec!["a".into(), "b".into()],
            resource: None,
            timeout: Duration::from_secs(30),
        }
    }

    #[test]
    fn credentials_without_an_oauth_app_are_labeled_by_token_endpoint_host() {
        assert_eq!(
            provider_label(Some("google"), "https://oauth2.googleapis.com/token"),
            "google"
        );
        assert_eq!(
            provider_label(None, "https://api.preqin.com/connect/token"),
            "api.preqin.com"
        );
        assert_eq!(provider_label(None, "not a url"), "unknown");
    }

    #[test]
    fn providers_decide_whether_refreshes_re_request_scopes() {
        for (provider, scope) in [
            (None, Some("a b")),
            (Some("google"), Some("a b")),
            (Some("microsoft"), Some("a b")),
            (Some("slack"), None),
            (Some("github"), None),
        ] {
            let form = oauth_form(&credential(provider), "refresh_token", vec![]).unwrap();
            let sent = form
                .iter()
                .find(|(name, _)| *name == "scope")
                .map(|(_, value)| value.as_str());
            assert_eq!(sent, scope, "{provider:?}");
        }
        assert_eq!(
            oauth_form(&credential(Some("unlisted")), "refresh_token", vec![])
                .unwrap_err()
                .reason(),
            "unknown_provider"
        );
    }

    #[test]
    fn public_client_refresh_omits_client_secret() {
        let mut cred = credential(Some("custom"));
        cred.resource = Some("https://api.example.test/mcp".into());
        let form =
            oauth_form(&cred, "refresh_token", vec![("refresh_token", "RT".into())]).unwrap();
        assert_eq!(
            form,
            vec![
                ("grant_type", "refresh_token".into()),
                ("refresh_token", "RT".into()),
                ("client_id", "cid".into()),
                ("resource", "https://api.example.test/mcp".into()),
            ]
        );
    }

    #[test]
    fn github_app_jwt_signs_with_pkcs1_and_pkcs8_rsa_keys() {
        let now = Utc::now().timestamp();
        let pub_pem = wrap_pem("PUBLIC KEY", TEST_PUB_BODY);
        let decoding = DecodingKey::from_rsa_pem(pub_pem.as_bytes()).unwrap();
        let mut validation = Validation::new(Algorithm::RS256);
        validation.validate_exp = true;

        for (label, body) in [
            ("RSA PRIVATE KEY", TEST_PKCS1_BODY),
            ("PRIVATE KEY", TEST_PKCS8_BODY),
        ] {
            let pem = wrap_pem(label, body);
            let token = github_app_jwt("123456", &pem, now).unwrap();
            let decoded =
                jsonwebtoken::decode::<DecodedGitHubClaims>(&token, &decoding, &validation)
                    .unwrap();
            assert_eq!(decoded.header.alg, Algorithm::RS256);
            assert_eq!(decoded.claims.iss, "123456");
            assert_eq!(decoded.claims.iat, now - 60);
            assert_eq!(decoded.claims.exp, now + 540);
        }

        assert_eq!(
            github_app_jwt("123456", "not-a-pem-key", now)
                .unwrap_err()
                .reason(),
            "invalid_private_key"
        );
        assert_eq!(
            github_app_jwt("123456", &"x".repeat(super::MAX_PRIVATE_KEY_BYTES + 1), now)
                .unwrap_err()
                .reason(),
            "invalid_private_key"
        );
        assert!(super::is_valid_github_app_endpoint(
            "https://api.github.com/app/installations/12345/access_tokens"
        ));
        assert!(!super::is_valid_github_app_endpoint(
            "https://evil.example/app/installations/12345/access_tokens"
        ));
    }

    #[tokio::test]
    async fn github_app_grant_exchanges_signed_jwt_for_installation_token() {
        type CapturedRequest = Arc<Mutex<Option<(HeaderMap, String)>>>;
        let captured: CapturedRequest = Arc::default();
        let expires_at = (Utc::now() + TimeDelta::seconds(3600)).to_rfc3339();
        let response_body = format!(r#"{{"token":"ghs_install_tok","expires_at":"{expires_at}"}}"#);
        let app = Router::new()
            .route(
                "/app/installations/42/access_tokens",
                post(
                    move |State(captured): State<CapturedRequest>,
                          headers: HeaderMap,
                          body: String| {
                        let response_body = response_body.clone();
                        async move {
                            *captured.lock().unwrap() = Some((headers, body));
                            (StatusCode::CREATED, response_body)
                        }
                    },
                ),
            )
            .with_state(captured.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/app/installations/42/access_tokens",
            listener.local_addr().unwrap()
        );
        tokio::spawn(async move { axum::serve(listener, app).await });

        let mut cred = credential(None);
        cred.grant = "github_app".into();
        cred.token_endpoint = url;
        cred.client_id = Some("99999".into());
        cred.private_key = Some(wrap_pem("RSA PRIVATE KEY", TEST_PKCS1_BODY));
        cred.refresh_token = None;

        let client = TokenClient::new().unwrap();
        let outcome = refresh(&cred, &client).await.unwrap();
        let Outcome::Refreshed {
            token,
            clear_refresh_token,
        } = outcome
        else {
            panic!("expected refreshed outcome");
        };
        assert!(!clear_refresh_token);
        assert_eq!(token.access_token, "ghs_install_tok");
        assert_eq!(token.refresh_token, None);
        assert!((3590..=3601).contains(&token.expires_in.unwrap()));

        let (headers, body) = captured.lock().unwrap().take().unwrap();
        assert!(body.is_empty());
        assert_eq!(
            headers.get("accept").and_then(|v| v.to_str().ok()),
            Some("application/vnd.github+json")
        );
        assert_eq!(
            headers
                .get("x-github-api-version")
                .and_then(|v| v.to_str().ok()),
            Some("2022-11-28")
        );
        let auth = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap();
        let jwt = auth.strip_prefix("Bearer ").unwrap();
        let pub_pem = wrap_pem("PUBLIC KEY", TEST_PUB_BODY);
        let decoded = jsonwebtoken::decode::<DecodedGitHubClaims>(
            jwt,
            &DecodingKey::from_rsa_pem(pub_pem.as_bytes()).unwrap(),
            &Validation::new(Algorithm::RS256),
        )
        .unwrap();
        assert_eq!(decoded.claims.iss, "99999");
    }

    #[tokio::test]
    async fn gcp_workload_identity_impersonates_via_metadata_server() {
        use axum::{
            Router,
            http::{HeaderMap, StatusCode},
            routing::{get, post},
        };
        use serde_json::{Value, json};
        use std::sync::{Arc, Mutex};

        use crate::client::{GcpWorkloadIdentityConfig, TokenClient};

        let captured = Arc::new(Mutex::new(
            Vec::<(String, Option<String>, Option<String>)>::new(),
        ));
        let captured_meta = captured.clone();
        let captured_iam = captured.clone();

        let app = Router::new()
            .route(
                "/metadata/token",
                get(move |headers: HeaderMap| {
                    let captured = captured_meta.clone();
                    async move {
                        let flavor = headers
                            .get("metadata-flavor")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned);
                        captured
                            .lock()
                            .unwrap()
                            .push(("metadata".into(), flavor, None));
                        (
                            StatusCode::OK,
                            json!({"access_token": "base-tok", "expires_in": 3600}).to_string(),
                        )
                    }
                }),
            )
            .route(
                "/v1/projects/-/serviceAccounts/{account}",
                post(move |headers: HeaderMap, body: String| {
                    let captured = captured_iam.clone();
                    async move {
                        let auth = headers
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned);
                        captured
                            .lock()
                            .unwrap()
                            .push(("impersonate".into(), auth, Some(body)));
                        (
                            StatusCode::OK,
                            json!({
                                "accessToken": "impersonated-tok",
                                "expireTime": "2099-01-01T00:00:00Z"
                            })
                            .to_string(),
                        )
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });

        let client = TokenClient::with_gcp_workload_identity(GcpWorkloadIdentityConfig {
            audience: None,
            metadata_token_url: format!("http://{addr}/metadata/token"),
            iam_credentials_base_url: format!("http://{addr}"),
            ..Default::default()
        })
        .unwrap();

        let mut cred = credential(None);
        cred.grant = "gcp_workload_identity".into();
        // Even if a stored row somehow held a non-IAM URL, the broker ignores
        // it and always sends the base token to its pinned IAM Credentials host.
        cred.token_endpoint = "https://attacker.example/steal".into();
        cred.client_id = Some("target@proj.iam.gserviceaccount.com".into());
        cred.scopes = vec!["https://www.googleapis.com/auth/devstorage.read_only".into()];

        let outcome = super::refresh(&cred, &client).await.unwrap();
        let super::Outcome::Refreshed { token, .. } = outcome else {
            panic!("expected refreshed token");
        };
        assert_eq!(token.access_token, "impersonated-tok");
        assert!(token.expires_in.unwrap() > 0);

        {
            let log = captured.lock().unwrap();
            assert_eq!(log.len(), 2);
            assert_eq!(log[0].0, "metadata");
            assert_eq!(log[0].1.as_deref(), Some("Google"));
            assert_eq!(log[1].0, "impersonate");
            assert_eq!(log[1].1.as_deref(), Some("Bearer base-tok"));
            let iam_body: Value = serde_json::from_str(log[1].2.as_deref().unwrap()).unwrap();
            assert_eq!(
                iam_body,
                json!({"scope": ["https://www.googleapis.com/auth/devstorage.read_only"]})
            );
        }

        // An invalid or missing service account fails before calling the metadata server.
        let mut invalid = cred;
        invalid.client_id = Some("bad/sa@proj.iam.gserviceaccount.com".into());
        let err = super::refresh(&invalid, &client).await.err().unwrap();
        assert_eq!(err.reason(), "invalid_gcp_service_account");
        invalid.client_id = Some("not-a-gcp-sa@example.com".into());
        let err = super::refresh(&invalid, &client).await.err().unwrap();
        assert_eq!(err.reason(), "invalid_gcp_service_account");
        invalid.client_id = None;
        let err = super::refresh(&invalid, &client).await.err().unwrap();
        assert_eq!(err.reason(), "missing_client_id");
        assert_eq!(captured.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn gcp_workload_identity_uses_sts_when_audience_configured() {
        use axum::{
            Router,
            http::{HeaderMap, StatusCode},
            routing::post,
        };
        use serde_json::{Value, json};
        use std::sync::{Arc, Mutex};

        use crate::client::{GcpWorkloadIdentityConfig, TokenClient};

        let token_file =
            std::env::temp_dir().join(format!("centaur-wi-test-{}.jwt", rand::random::<u64>()));
        std::fs::write(&token_file, "k8s-projected-jwt\n").unwrap();

        let sts_bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sts_capture = sts_bodies.clone();
        let iam_auths = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
        let iam_capture = iam_auths.clone();
        let app = Router::new()
            .route(
                "/sts",
                post(move |body: String| {
                    let capture = sts_capture.clone();
                    async move {
                        capture
                            .lock()
                            .unwrap()
                            .push(serde_json::from_str(&body).unwrap());
                        (
                            StatusCode::OK,
                            json!({"access_token": "sts-base-tok", "expires_in": 1800}).to_string(),
                        )
                    }
                }),
            )
            .route(
                "/v1/projects/-/serviceAccounts/{account}",
                post(move |headers: HeaderMap, _body: String| {
                    let capture = iam_capture.clone();
                    async move {
                        let auth = headers
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned);
                        capture.lock().unwrap().push(auth);
                        (
                            StatusCode::OK,
                            json!({
                                "accessToken": "sts-impersonated-tok",
                                "expireTime": "2099-01-01T00:00:00Z"
                            })
                            .to_string(),
                        )
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });

        let client = TokenClient::with_gcp_workload_identity(GcpWorkloadIdentityConfig {
            audience: Some("//iam.googleapis.com/projects/123/locations/global/workloadIdentityPools/p/providers/k8s".into()),
            token_path: token_file.to_string_lossy().into_owned(),
            sts_url: format!("http://{addr}/sts"),
            iam_credentials_base_url: format!("http://{addr}"),
            ..Default::default()
        })
        .unwrap();

        let mut cred = credential(None);
        cred.grant = "gcp_workload_identity".into();
        cred.token_endpoint = "https://iamcredentials.googleapis.com".into();
        cred.client_id = Some("target@proj.iam.gserviceaccount.com".into());
        cred.scopes = vec![];

        let outcome = super::refresh(&cred, &client).await.unwrap();
        let _ = std::fs::remove_file(&token_file);
        let super::Outcome::Refreshed { token, .. } = outcome else {
            panic!("expected refreshed token");
        };
        assert_eq!(token.access_token, "sts-impersonated-tok");
        assert!(token.expires_in.unwrap() > 0);

        let bodies = sts_bodies.lock().unwrap();
        assert_eq!(bodies.len(), 1);
        assert_eq!(bodies[0]["subjectToken"], "k8s-projected-jwt");
        assert_eq!(
            bodies[0]["scope"],
            "https://www.googleapis.com/auth/cloud-platform"
        );
        assert_eq!(
            iam_auths.lock().unwrap().as_slice(),
            &[Some("Bearer sts-base-tok".to_owned())]
        );
    }
}
