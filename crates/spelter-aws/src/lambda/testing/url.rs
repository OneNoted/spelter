//! What a function URL hands a function for one HTTP request, and what it
//! makes of the function's answer, as
//! <https://docs.aws.amazon.com/lambda/latest/dg/urls-invocation.html>
//! describes them. Both are built with the `aws_lambda_events` types that
//! `lambda_http` reads and writes inside the function.

use std::time::{SystemTime, UNIX_EPOCH};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use lambda_http::aws_lambda_events::apigw::{
    ApiGatewayV2httpRequest, ApiGatewayV2httpRequestContext,
    ApiGatewayV2httpRequestContextHttpDescription, ApiGatewayV2httpResponse,
};
use lambda_http::aws_lambda_events::encodings::Body;
use lambda_http::aws_lambda_events::query_map::QueryMap;
use lambda_http::http::{HeaderMap, HeaderName, HeaderValue, Method};
use spelter::{Error, Result};

use super::HttpResponse;

/// The most a synchronous invocation may send, event included. Lambda
/// documents 6 MB for the request and 6 MB for the response
/// (<https://docs.aws.amazon.com/lambda/latest/dg/gettingstarted-limits.html>).
/// The exact count is observed, not documented: Lambda refuses more with
/// "Request must be smaller than 6291456 bytes".
pub(crate) const REQUEST_LIMIT: usize = 6 * 1024 * 1024;

/// The most a function may answer a synchronous invocation with: 6 MB, as
/// documented. The exact count is observed, not documented: Lambda fails a
/// larger answer with `Function.ResponseSizeTooLarge`, naming this size.
pub(crate) const RESPONSE_LIMIT: usize = 6 * 1024 * 1024 + 100;

/// The host a local function URL claims to be.
const DOMAIN: &str = "local.lambda-url.us-east-1.on.aws";

/// Whether Lambda hands a body of this type to the function as text.
/// Function URLs do not publish their list; this is the one AWS publishes
/// for the same payload in load balancer events
/// (<https://docs.aws.amazon.com/elasticloadbalancing/latest/application/lambda-functions.html>):
/// an encoded body, or one of any other type, or of no type, is base64.
fn textual(content_type: Option<&str>, content_encoding: Option<&str>) -> bool {
    if content_encoding.is_some() {
        return false;
    }
    let Some(content_type) = content_type else {
        return false;
    };
    let essence = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    essence.starts_with("text/")
        || matches!(
            essence.as_str(),
            "application/json" | "application/javascript" | "application/xml"
        )
}

/// The event a function URL hands the function for this request.
pub(super) fn event(
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> Result<ApiGatewayV2httpRequest> {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let method: Method = method
        .parse()
        .map_err(|_| Error::invalid(format!("{method} is not an HTTP method")))?;
    let mut map = HeaderMap::new();
    let mut cookies = Vec::new();
    for (name, value) in headers {
        let name = name.to_ascii_lowercase();
        // Cookies arrive as a list of their own, not as a header.
        if name == "cookie" {
            cookies.extend(
                value
                    .split(';')
                    .map(str::trim)
                    .filter(|c| !c.is_empty())
                    .map(str::to_owned),
            );
            continue;
        }
        let name = HeaderName::try_from(name.as_str())
            .map_err(|_| Error::invalid(format!("{name} is not a header name")))?;
        // A repeated header is one value, its values joined by commas.
        let joined = match map.get(&name).and_then(|v| v.to_str().ok()) {
            Some(before) => format!("{before},{value}"),
            None => (*value).to_owned(),
        };
        map.insert(
            name,
            HeaderValue::try_from(joined)
                .map_err(|_| Error::invalid("a header value that HTTP cannot carry"))?,
        );
    }
    map.entry("host")
        .or_insert(HeaderValue::from_static(DOMAIN));
    for (name, value) in [
        ("x-forwarded-proto", "https"),
        ("x-forwarded-port", "443"),
        ("x-forwarded-for", "127.0.0.1"),
    ] {
        map.insert(name, HeaderValue::from_static(value));
    }
    let text = |name| map.get(name).and_then(|v: &HeaderValue| v.to_str().ok());
    let (body, encoded) = if body.is_empty() {
        (None, false)
    } else {
        match std::str::from_utf8(body) {
            Ok(text_body) if textual(text("content-type"), text("content-encoding")) => {
                (Some(text_body.to_owned()), false)
            }
            _ => (Some(STANDARD.encode(body)), true),
        }
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let mut http = ApiGatewayV2httpRequestContextHttpDescription::default();
    http.method = method;
    http.path = Some(path.to_owned());
    http.protocol = Some("HTTP/1.1".into());
    http.source_ip = Some("127.0.0.1".into());
    http.user_agent = text("user-agent").map(str::to_owned);
    let mut context = ApiGatewayV2httpRequestContext::default();
    context.route_key = Some("$default".into());
    context.account_id = Some("anonymous".into());
    context.stage = Some("$default".into());
    context.request_id = Some(format!("local-{}", now.as_nanos()));
    context.apiid = Some("local".into());
    context.domain_name = Some(DOMAIN.into());
    context.domain_prefix = Some("local".into());
    context.time = Some(clock(now.as_secs()));
    context.time_epoch = now.as_millis() as i64;
    context.http = http;
    let mut event = ApiGatewayV2httpRequest::default();
    event.version = Some("2.0".into());
    event.route_key = Some("$default".into());
    event.raw_path = Some(path.to_owned());
    event.raw_query_string = Some(query.to_owned());
    // Repeated parameters are joined by commas when written.
    event.query_string_parameters = query.parse::<QueryMap>().unwrap_or_default();
    event.cookies = (!cookies.is_empty()).then_some(cookies);
    event.headers = map;
    event.request_context = context;
    event.body = body;
    event.is_base64_encoded = encoded;
    Ok(event)
}

/// What the caller of a function URL gets for the function's answer.
pub(super) fn response(reply: &[u8]) -> Result<HttpResponse> {
    let value: serde_json::Value = serde_json::from_slice(reply)
        .map_err(|_| Error::msg("the function answered with something other than JSON"))?;
    // An answer that is not a response is the body of one.
    if value.get("statusCode").is_none() {
        return Ok(HttpResponse {
            status: 200,
            headers: [("content-type".to_owned(), "application/json".to_owned())].into(),
            cookies: Vec::new(),
            body: match value {
                serde_json::Value::String(text) => text.into_bytes(),
                other => other.to_string().into_bytes(),
            },
        });
    }
    let response: ApiGatewayV2httpResponse = serde_json::from_value(value)
        .map_err(|error| Error::msg(format!("the function's response is malformed: {error}")))?;
    let body = match response.body {
        None | Some(Body::Empty) => Vec::new(),
        Some(Body::Text(text)) if response.is_base64_encoded => STANDARD
            .decode(text)
            .map_err(|_| Error::msg("the function's base64 body is not base64"))?,
        Some(Body::Text(text)) => text.into_bytes(),
        Some(Body::Binary(bytes)) => bytes,
        Some(_) => Vec::new(),
    };
    let mut headers = std::collections::BTreeMap::new();
    for (name, value) in response
        .headers
        .iter()
        .chain(response.multi_value_headers.iter())
    {
        if let Ok(value) = value.to_str() {
            headers
                .entry(name.as_str().to_owned())
                .and_modify(|v: &mut String| {
                    v.push(',');
                    v.push_str(value)
                })
                .or_insert_with(|| value.to_owned());
        }
    }
    Ok(HttpResponse {
        status: u16::try_from(response.status_code)
            .ok()
            .filter(|s| (100..=599).contains(s))
            .ok_or_else(|| Error::msg("the function answered with an invalid status code"))?,
        headers,
        cookies: response.cookies,
        body,
    })
}

/// A time as function URL events give it: `12/Mar/2020:19:03:58 +0000`.
fn clock(seconds: u64) -> String {
    let days = (seconds / 86_400) as i64;
    let rest = seconds % 86_400;
    // Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    format!(
        "{day:02}/{}/{year}:{:02}:{:02}:{:02} +0000",
        MONTHS[(month - 1) as usize],
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

#[cfg(test)]
mod tests {
    use super::{clock, event, response, textual};

    #[test]
    fn times_read_as_function_urls_write_them() {
        assert_eq!(clock(1_583_348_638), "04/Mar/2020:19:03:58 +0000");
        assert_eq!(clock(0), "01/Jan/1970:00:00:00 +0000");
    }

    #[test]
    fn a_body_is_text_only_for_the_types_lambda_treats_as_text() {
        assert!(textual(Some("text/plain; charset=utf-8"), None));
        assert!(textual(Some("Application/JSON"), None));
        assert!(!textual(Some("application/json"), Some("gzip")));
        assert!(!textual(Some("application/x-www-form-urlencoded"), None));
        assert!(!textual(None, None));
    }

    #[test]
    fn the_event_is_what_lambda_hands_a_function() {
        let handed = event(
            "POST",
            "/notes?a=1&a=2",
            &[
                ("X-Many", "one"),
                ("x-many", "two"),
                ("Cookie", "a=1; b=2"),
                ("content-type", "text/plain"),
            ],
            b"milk",
        )
        .unwrap();
        let json = serde_json::to_value(&handed).unwrap();
        assert_eq!(json["headers"]["x-many"], "one,two");
        assert!(json["headers"].get("cookie").is_none());
        assert_eq!(json["cookies"], serde_json::json!(["a=1", "b=2"]));
        assert_eq!(json["rawQueryString"], "a=1&a=2");
        assert_eq!(json["queryStringParameters"]["a"], "1,2");
        assert_eq!(json["body"], "milk");
        assert_eq!(json["isBase64Encoded"], false);
        assert!(json["headers"].get("content-type").is_some());
        let untyped = event("POST", "/", &[], b"milk").unwrap();
        assert!(untyped.headers.get("content-type").is_none());
        assert!(untyped.is_base64_encoded);
        let empty = event("GET", "/", &[], b"").unwrap();
        assert_eq!((empty.body, empty.is_base64_encoded), (None, false));
    }

    #[test]
    fn an_answer_is_read_as_a_function_url_reads_it() {
        let answer = br#"{"statusCode":201,"headers":{"x-a":"1,2"},"multiValueHeaders":{},"body":"AP8=","isBase64Encoded":true,"cookies":["a=1","b=2"]}"#;
        let read = response(answer).unwrap();
        assert_eq!(read.status, 201);
        assert_eq!(read.headers["x-a"], "1,2");
        assert_eq!(read.cookies, ["a=1", "b=2"]);
        assert_eq!(read.body, [0, 255]);
        let plain = response(br#"{"message":"hi"}"#).unwrap();
        assert_eq!(plain.status, 200);
        assert_eq!(plain.headers["content-type"], "application/json");
        assert_eq!(plain.body, br#"{"message":"hi"}"#);
    }
}
