//! AWS Signature Version 4, for the APIs of `DynamoDB`, Athena and Redshift and the sign-in tokens of RDS: a canonical request, a string to sign and an HMAC-SHA256 chain
//! from the secret key. Small enough to keep here rather than pull in the AWS SDK.

use crate::error::{Error, Result};
use hyper::header::{self, HeaderName, HeaderValue};
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fmt::Write;
use std::time::{SystemTime, UNIX_EPOCH};

const BLOCK: usize = 64;

pub fn hmac(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut k = [0u8; BLOCK];
    if key.len() > BLOCK {
        k[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let pad = |b: u8| k.map(|x| x ^ b);
    let inner = Sha256::new().chain_update(pad(0x36)).chain_update(data).finalize();
    Sha256::new().chain_update(pad(0x5c)).chain_update(inner).finalize().into()
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |s, b| s + &format!("{b:02x}"))
}

/// The time as `20150830T123600Z`, and its date `20150830`.
pub fn amz_date(at: SystemTime) -> (String, String) {
    let secs = at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let days = i64::try_from(secs / 86_400).unwrap_or(0);
    let rest = secs % 86_400;
    // Howard Hinnant's days-to-civil.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let date = format!("{year:04}{month:02}{day:02}");
    (format!("{date}T{:02}{:02}{:02}Z", rest / 3600, rest % 3600 / 60, rest % 60), date)
}

/// What one request is signed over.
pub struct Request<'a> {
    pub method: &'a str,
    pub path: &'a str,
    /// Already in canonical form (sorted, URI-encoded); empty for none.
    pub query: &'a str,
    /// Lower-case names with trimmed values, `host` and `x-amz-date` among them.
    pub headers: &'a [(&'a str, &'a str)],
    pub body: &'a [u8],
}

/// The `Authorization` header for `r`, signed for `service` in `region` at `amz_date` (with `date` its day).
pub fn authorization(
    r: &Request,
    access_key: &str,
    secret: &str,
    region: &str,
    service: &str,
    at: (&str, &str),
) -> String {
    let (scope, signed, signature) = signature(r, secret, region, service, at);
    format!("AWS4-HMAC-SHA256 Credential={access_key}/{scope}, SignedHeaders={signed}, Signature={signature}")
}

/// The scope `r` is signed in, the names of its signed headers, and its signature.
fn signature(
    r: &Request,
    secret: &str,
    region: &str,
    service: &str,
    (amz_date, date): (&str, &str),
) -> (String, String, String) {
    let mut headers: Vec<&(&str, &str)> = r.headers.iter().collect();
    headers.sort_by_key(|(name, _)| *name);
    let canonical_headers = headers.iter().fold(String::new(), |mut s, (n, v)| {
        let _ = writeln!(s, "{n}:{v}"); // writing to a String can't fail
        s
    });
    let signed: Vec<&str> = headers.iter().map(|(n, _)| *n).collect();
    let signed = signed.join(";");
    let canonical = format!(
        "{}\n{}\n{}\n{canonical_headers}\n{signed}\n{}",
        r.method,
        r.path,
        r.query,
        hex(&Sha256::digest(r.body))
    );
    let scope = format!("{date}/{region}/{service}/aws4_request");
    let to_sign = format!("AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}", hex(&Sha256::digest(canonical.as_bytes())));
    let key = [region, service, "aws4_request"]
        .iter()
        .fold(hmac(format!("AWS4{secret}").as_bytes(), date.as_bytes()), |k, part| hmac(&k, part.as_bytes()));
    (scope, signed, hex(&hmac(&key, to_sign.as_bytes())))
}

/// `text` as a query's part: everything but letters, digits and `-._~` as `%XX`.
pub fn encode(text: &str) -> String {
    text.bytes().fold(String::new(), |s, b| {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            s + &char::from(b).to_string()
        } else {
            s + &format!("%{b:02X}")
        }
    })
}

/// The token that signs `user` in to the RDS server at `host` (`name:port`) for the 15 minutes after `at`: the address
/// of a request to connect, signed in its query, without its scheme.
pub fn rds_token(host: &str, user: &str, region: &str, keys: &Keys, at: SystemTime) -> String {
    let (amz_date, date) = amz_date(at);
    let credential = format!("{}/{date}/{region}/rds-db/aws4_request", keys.id);
    // In the order of their names, as the signature wants them.
    let mut query = format!(
        "Action=connect&DBUser={}&X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential={}&X-Amz-Date={amz_date}&X-Amz-Expires=900",
        encode(user),
        encode(&credential)
    );
    if let Some(token) = &keys.token {
        query += "&X-Amz-Security-Token=";
        query += &encode(token.expose_secret());
    }
    query += "&X-Amz-SignedHeaders=host";
    let r = Request { method: "GET", path: "/", query: &query, headers: &[("host", host)], body: b"" };
    let (_, _, signature) = signature(&r, keys.secret.expose_secret(), region, "rds-db", (&amz_date, &date));
    format!("{host}/?{query}&X-Amz-Signature={signature}")
}

/// An access key, with the session token temporary ones come with.
pub struct Keys {
    pub id: String,
    pub secret: SecretString,
    pub token: Option<SecretString>,
}

/// The headers of a signed POST of `body` to `/` on `host`, which asks a JSON API of AWS for `target`. The older APIs
/// (Redshift's) name the action in the body, so `target` is empty.
pub fn post_headers(
    host: &str,
    target: &str,
    content_type: &str,
    keys: &Keys,
    region: &str,
    service: &str,
    body: &[u8],
) -> Result<Vec<(HeaderName, HeaderValue)>> {
    let (amz_date, date) = amz_date(SystemTime::now());
    let mut headers = vec![("content-type", content_type), ("host", host), ("x-amz-date", amz_date.as_str())];
    if !target.is_empty() {
        headers.push(("x-amz-target", target));
    }
    if let Some(token) = &keys.token {
        headers.push(("x-amz-security-token", token.expose_secret()));
    }
    let signed = Request { method: "POST", path: "/", query: "", headers: &headers, body };
    let auth = authorization(&signed, &keys.id, keys.secret.expose_secret(), region, service, (&amz_date, &date));
    let value = |v: &str| {
        let mut value = HeaderValue::from_str(v)
            .map_err(|_| Error::Invalid("the access key has characters a header can't hold"))?;
        value.set_sensitive(true);
        Ok::<_, Error>(value)
    };
    // The client sets Host itself.
    let mut out = vec![(header::AUTHORIZATION, value(&auth)?)];
    for (name, v) in headers.into_iter().filter(|(name, _)| *name != "host") {
        out.push((HeaderName::from_static(name), value(v)?));
    }
    Ok(out)
}

/// A JSON API's answer, or what its error says: `Kind: message`.
pub fn answer(status: u16, bytes: &[u8]) -> std::result::Result<Value, String> {
    let answer: Value =
        serde_json::from_slice(bytes).unwrap_or_else(|_| json!({ "message": String::from_utf8_lossy(bytes) }));
    if (200..300).contains(&status) {
        return Ok(answer);
    }
    let kind = answer.get("__type").and_then(Value::as_str).and_then(|t| t.rsplit('#').next()).unwrap_or("error");
    let message = answer.get("message").or_else(|| answer.get("Message")).and_then(Value::as_str).unwrap_or("");
    Err(format!("{kind}: {message}").trim_end_matches(": ").to_string())
}

#[cfg(test)]
mod tests {
    use super::{Keys, Request, amz_date, authorization, encode, hex, hmac, rds_token};
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn hmac_should_match_rfc_4231_test_case_2() {
        assert_eq!(
            hex(&hmac(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn amz_date_should_write_the_time_in_utc() {
        let at = UNIX_EPOCH + Duration::from_mins(24_015_636); // 2015-08-30 12:36:00 UTC
        assert_eq!(amz_date(at), ("20150830T123600Z".into(), "20150830".into()));
        assert_eq!(amz_date(UNIX_EPOCH + Duration::from_hours(264_384)).1, "20000229");
    }

    /// The values of botocore's own test, whose signature covers the same query in the order of its names.
    #[test]
    fn rds_token_should_match_the_aws_sdk() {
        let keys = Keys { id: "akid".into(), secret: "skid".to_string().into(), token: None };
        let at = UNIX_EPOCH + Duration::from_secs(1_478_540_373); // 2016-11-07 17:39:33 UTC
        let host = "prod-instance.us-east-1.rds.amazonaws.com:3306";
        assert_eq!(
            rds_token(host, "someusername", "us-east-1", &keys, at),
            "prod-instance.us-east-1.rds.amazonaws.com:3306/?Action=connect&DBUser=someusername\
             &X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=akid%2F20161107%2Fus-east-1%2Frds-db%2Faws4_request\
             &X-Amz-Date=20161107T173933Z&X-Amz-Expires=900&X-Amz-SignedHeaders=host\
             &X-Amz-Signature=d1138cdbc0ca63eec012ec0fc6c2267e03642168f5884a7795320d4c18374c61"
        );
        let keys = Keys { token: Some("a+b/=".to_string().into()), ..keys };
        let token = rds_token(host, "o k", "us-east-1", &keys, at);
        assert!(
            token.contains("&DBUser=o%20k&") && token.contains("=900&X-Amz-Security-Token=a%2Bb%2F%3D&"),
            "{token}"
        );
        assert_eq!(encode("é~"), "%C3%A9~");
    }

    /// The example in AWS's "Create a signed AWS API request" (IAM `ListUsers`).
    #[test]
    fn authorization_should_match_aws_documented_example() {
        let r = Request {
            method: "GET",
            path: "/",
            query: "Action=ListUsers&Version=2010-05-08",
            headers: &[
                ("content-type", "application/x-www-form-urlencoded; charset=utf-8"),
                ("host", "iam.amazonaws.com"),
                ("x-amz-date", "20150830T123600Z"),
            ],
            body: b"",
        };
        let auth = authorization(
            &r,
            "AKIDEXAMPLE",
            "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
            "us-east-1",
            "iam",
            ("20150830T123600Z", "20150830"),
        );
        assert_eq!(
            auth,
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/iam/aws4_request, \
             SignedHeaders=content-type;host;x-amz-date, \
             Signature=5d672d79c15b13162d9279b0855cfba6789a8edb4c82c400e06b5924a6f2b5d7"
        );
    }
}
