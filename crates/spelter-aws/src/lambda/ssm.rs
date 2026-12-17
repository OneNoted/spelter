//! Minimal Systems Manager `GetParameter` read using `aws-sigv4` and
//! `aws-smithy-http-client` so Lambda binaries do not link `aws-sdk-ssm`.

use std::time::{Duration, SystemTime};

use aws_config::SdkConfig;
use aws_credential_types::{Credentials, provider::ProvideCredentials};
use aws_sigv4::http_request::{SignableBody, SignableRequest, SigningSettings, sign};
use aws_sigv4::sign::v4;
use aws_smithy_http_client::{Connector, proxy::ProxyConfig, tls};
use aws_smithy_runtime_api::client::{http::HttpConnector, identity::Identity};
use aws_smithy_runtime_api::http::Request as HttpRequest;
use aws_smithy_types::{body::SdkBody, byte_stream::ByteStream};
use spelter::{Error, ErrorKind, Result};

const MAX_ATTEMPTS: usize = 5;
const TIMEOUT: Duration = Duration::from_secs(15);
const CTX: &str = "reading the function's secrets";
const HEADERS: [(&str, &str); 2] = [
    ("content-type", "application/x-amz-json-1.1"),
    ("x-amz-target", "AmazonSSM.GetParameter"),
];

/// Fetch one pinned `SecureString` parameter version with decryption.
pub(super) async fn get_parameter(cfg: &SdkConfig, name: &str, version: i64) -> Result<String> {
    let tls = tls::Provider::Rustls(tls::rustls_provider::CryptoMode::AwsLc);
    let conn = Connector::builder()
        .proxy_config(ProxyConfig::from_env())
        .tls_provider(tls)
        .build();
    fetch(cfg, name, version, &conn, Duration::from_millis(100)).await
}

async fn fetch(
    cfg: &SdkConfig,
    name: &str,
    version: i64,
    conn: &dyn HttpConnector,
    base: Duration,
) -> Result<String> {
    let Some(region) = cfg.region().map(|r| r.as_ref()) else {
        return Err(Error::invalid("AWS region is not configured"));
    };
    let Some(src) = cfg.credentials_provider() else {
        return Err(Error::msg("AWS credentials are not configured"));
    };
    let env_url = std::env::var("AWS_ENDPOINT_URL_SSM")
        .ok()
        .filter(|s| !s.is_empty());
    let cn = if region.starts_with("cn-") { ".cn" } else { "" };
    let uri = cfg.endpoint_url().map(str::to_owned).or(env_url);
    let uri = uri.unwrap_or_else(|| format!("https://ssm.{region}.amazonaws.com{cn}/"));
    let req_body = serde_json::json!({"Name": format!("{name}:{version}"), "WithDecryption": true});
    let body = serde_json::to_vec(&req_body)?;

    for attempt in 0..MAX_ATTEMPTS {
        let creds = src
            .provide_credentials()
            .await
            .map_err(|e| fail(ErrorKind::Other, e))?;
        let now = cfg.time_source().map_or_else(SystemTime::now, |s| s.now());
        let sig = sign_post(&uri, &HEADERS, &body, ("ssm", region), creds, now)?;
        let mut req = HttpRequest::new(SdkBody::from(body.clone()));
        req.set_method("POST")
            .and_then(|_| req.set_uri(uri.as_str()))
            .map_err(|e| fail(ErrorKind::Other, e))?;
        for (k, v) in HEADERS {
            req.headers_mut().insert(k, v);
        }
        for (k, v) in sig.headers() {
            req.headers_mut().insert(k.to_owned(), v.to_owned());
        }

        let send = async {
            let res = conn
                .call(req)
                .await
                .map_err(|e| fail(ErrorKind::NotReady, e))?;
            let status = res.status().as_u16();
            let after = res
                .headers()
                .get("retry-after")
                .and_then(|v| v.trim().parse().ok());
            let b = ByteStream::new(res.into_body())
                .collect()
                .await
                .map_err(|e| fail(ErrorKind::NotReady, e))?;
            Ok((status, after, b.into_bytes()))
        };
        let reply = tokio::time::timeout(TIMEOUT, send).await;
        let (error, after) = match reply {
            Ok(Ok((200, _, bytes))) => {
                let v: serde_json::Value = serde_json::from_slice(&bytes)
                    .map_err(|_| Error::invalid("SSM returned an invalid GetParameter response"))?;
                let p = &v["Parameter"];
                let ok = p["Version"].as_i64() == Some(version)
                    && p["Name"].as_str() == Some(name)
                    && p["Type"].as_str() == Some("SecureString");
                if ok && let Some(val) = p["Value"].as_str() {
                    return Ok(val.to_owned());
                }
                return Err(Error::invalid(
                    "SSM did not return the deployed SecureString version",
                ));
            }
            Ok(Ok((status, after, bytes))) => (map_error(status, &bytes), after),
            Ok(Err(e)) => (e, None),
            Err(_) => (
                fail(
                    ErrorKind::NotReady,
                    "timed out waiting for SSM GetParameter",
                ),
                None,
            ),
        };
        if error.kind() == ErrorKind::NotReady && attempt + 1 < MAX_ATTEMPTS {
            let exp = base
                .saturating_mul(1u32 << attempt.min(5))
                .min(Duration::from_secs(5));
            let wait = after.map_or(exp, |s| Duration::from_secs(s).max(exp));
            tokio::time::sleep(wait.min(Duration::from_secs(10))).await;
            continue;
        }
        return Err(error);
    }
    unreachable!("retry loop returns on final attempt")
}

fn fail(kind: ErrorKind, e: impl std::fmt::Display) -> Error {
    Error::new(kind, e.to_string()).context(CTX)
}

fn sign_post(
    uri: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    (service, region): (&str, &str),
    creds: Credentials,
    time: SystemTime,
) -> Result<aws_sigv4::http_request::SigningInstructions> {
    let id: Identity = creds.into();
    let params = v4::SigningParams::builder()
        .identity(&id)
        .region(region)
        .name(service)
        .time(time)
        .settings(SigningSettings::default())
        .build()
        .map_err(|e| fail(ErrorKind::Other, e))?
        .into();
    let body = SignableBody::Bytes(body);
    let req = SignableRequest::new("POST", uri, headers.iter().copied(), body)
        .map_err(|e| fail(ErrorKind::Other, e))?;
    Ok(sign(req, &params)
        .map_err(|e| fail(ErrorKind::Other, e))?
        .into_parts()
        .0)
}

fn map_error(status: u16, payload: &[u8]) -> Error {
    let v: serde_json::Value = serde_json::from_slice(payload).unwrap_or_default();
    let code = v["__type"]
        .as_str()
        .and_then(|k| k.rsplit('#').next())
        .filter(|s| !s.is_empty());
    let msg = v["message"]
        .as_str()
        .or(v["Message"].as_str())
        .filter(|s| !s.is_empty());
    let transient = code.is_some_and(|c| {
        c.contains("Throttl")
            || c.contains("Limit")
            || matches!(
                c,
                "TooManyRequestsException" | "SlowDown" | "ServiceUnavailable"
            )
            || matches!(c, "InternalServerError" | "InternalFailure")
    });
    let kind = match code {
        Some("ParameterNotFound" | "ParameterVersionNotFound") => ErrorKind::NotFound,
        Some("ValidationException") => ErrorKind::Invalid,
        _ if status == 404 => ErrorKind::NotFound,
        _ if status == 429 || status >= 500 || transient => ErrorKind::NotReady,
        _ => ErrorKind::Other,
    };
    let detail = match (code, msg) {
        (Some(c), Some(m)) => format!("{c}: {m}"),
        (Some(c), None) => c.to_owned(),
        (None, Some(m)) => format!("HTTP {status}: {m}"),
        (None, None) => format!("HTTP {status}"),
    };
    fail(kind, detail)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::time::UNIX_EPOCH;

    use aws_config::Region;
    use aws_credential_types::provider::SharedCredentialsProvider;
    use aws_smithy_runtime_api::client::http::HttpConnectorFuture;
    use aws_smithy_runtime_api::http::{Response, StatusCode};

    use super::*;

    #[derive(Debug)]
    struct Scripted(Mutex<VecDeque<(u16, &'static str)>>);
    impl HttpConnector for Scripted {
        fn call(&self, req: HttpRequest) -> HttpConnectorFuture {
            assert_eq!(req.headers().get("x-amz-security-token"), Some("tok"));
            assert_eq!(
                req.headers().get("x-amz-target"),
                Some("AmazonSSM.GetParameter")
            );
            assert!(req.headers().get("authorization").is_some());
            let (s, b) = self.0.lock().unwrap().pop_front().expect("reply");
            let res = Response::new(StatusCode::try_from(s).unwrap(), SdkBody::from(b));
            HttpConnectorFuture::ready(Ok(res))
        }
    }

    /// Compares `sign_post` against AWS Signing Test Suite vector `v4/post-sts-header-before`.
    #[test]
    fn matches_aws_sigv4_post_sts_vector() {
        const TOKEN: &str = "AQoDYXdzEPT//////////wEXAMPLEtc764bNrC9SAPBSM22wDOk4x4HIZ8j4FZTwdQWLWsKWHGBuFqwAeMicRXmxfpSPfIeoIYRqTflfKD8YUuwthAx7mSEI/qkPpKPi/kMcGdQrmGdeehM4IC1NtBmUpp2wUE8phUZampKsburEDy0KPkyQDYwT7WZ0wq5VSXDvp75YU9HFvlRd8Tx6q6fE8YQcHNVXAkiY9q6d+xo0rKwT38xVqr7ZD0u0iPPkUL64lIZbqBAz+scqKmlzm8FDrypNC9Yjc8fPOLn9FX9KSYvKTr4rvx3iSIlTJabIQwj2ICCR/oLxBA==";
        const AUTH: &str = "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, SignedHeaders=host;x-amz-date;x-amz-security-token, Signature=85d96828115b5dc0cfc3bd16ad9e210dd772bbebba041836c64533a82be05ead";
        let secret = "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY";
        let creds = Credentials::new("AKIDEXAMPLE", secret, Some(TOKEN.into()), None, "test");
        let ts = UNIX_EPOCH + Duration::from_secs(1_440_938_160);
        let uri = "https://example.amazonaws.com/";
        let sig = sign_post(uri, &[], &[], ("service", "us-east-1"), creds, ts).unwrap();
        let auth = sig.headers().find(|(k, _)| *k == "authorization");
        assert_eq!(auth, Some(("authorization", AUTH)));
    }

    #[tokio::test]
    async fn retries_and_maps_errors() {
        let creds = Credentials::new("AKIDEXAMPLE", "secret", Some("tok".into()), None, "test");
        let cfg = SdkConfig::builder()
            .region(Region::new("us-east-1"))
            .credentials_provider(SharedCredentialsProvider::new(creds))
            .endpoint_url("http://127.0.0.1:4566")
            .build();
        let ok = r#"{"Parameter":{"Name":"/a","Type":"SecureString","Value":"v","Version":3}}"#;
        let conn = |r: &[(u16, &'static str)]| Scripted(Mutex::new(r.iter().copied().collect()));
        let seq = conn(&[
            (400, r#"{"__type":"ThrottlingException"}"#),
            (503, "{}"),
            (200, ok),
        ]);
        assert_eq!(
            fetch(&cfg, "/a", 3, &seq, Duration::ZERO).await.unwrap(),
            "v"
        );
        let nf = conn(&[(400, r#"{"__type":"ParameterNotFound"}"#)]);
        assert_eq!(
            fetch(&cfg, "/a", 1, &nf, Duration::ZERO)
                .await
                .unwrap_err()
                .kind(),
            ErrorKind::NotFound
        );
        let ad = conn(&[(400, r#"{"__type":"AccessDeniedException"}"#)]);
        let msg = fetch(&cfg, "/a", 1, &ad, Duration::ZERO)
            .await
            .unwrap_err()
            .to_string();
        assert!(msg.contains("AccessDeniedException"));
    }
}
