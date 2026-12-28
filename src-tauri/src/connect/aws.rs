//! AWS access keys, from a profile of the AWS CLI, and signing in to RDS, Aurora and Redshift with them (IAM database
//! authentication): the keys are exchanged for a password that lasts 15 minutes, a new one for each sign-in.
//!
//! RDS takes a signed request as the password, which is written here. Redshift's API gives one, with the user name that
//! goes with it.

use crate::connect::store::{PasswordMode, Saved};
use crate::connect::tls::{Tls, TlsMode};
use crate::error::{Error, Result};
use crate::nosql::dynamo::sigv4;
pub use crate::nosql::dynamo::sigv4::Keys;
use crate::sql::db::{CONNECT_TIMEOUT, Engine};
use crate::sql::driver::http::{Endpoint, https_connector};
use hyper::header::{self, HeaderValue};
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};
use std::time::SystemTime;

/// The most an answer with a password may hold.
const MAX_ANSWER: usize = 1024 * 1024;

/// One setting of `profile` in the text of `~/.aws/credentials` or `~/.aws/config`, where sections are `[name]` or
/// `[profile name]`.
fn setting(text: &str, profile: &str, key: &str) -> Option<String> {
    let mut here = false;
    for line in text.lines() {
        if let Some(name) = line.trim_end().strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            let name = name.trim();
            here = name.strip_prefix("profile ").map_or(name, str::trim) == profile;
        } else if let Some((k, v)) = line.split_once('=').filter(|_| here)
            && k.trim().eq_ignore_ascii_case(key)
        {
            return Some(v.trim().to_string());
        }
    }
    None
}

/// `profile`'s own keys in the files' texts; None when it gets them another way (a role, SSO, a program).
fn kept_keys(files: &[String], profile: &str) -> Option<Keys> {
    let find = |text: &String, key: &str| setting(text, profile, key);
    if files.iter().any(|f| find(f, "role_arn").is_some()) {
        return None;
    }
    files.iter().find_map(|f| {
        Some(Keys {
            id: find(f, "aws_access_key_id")?,
            secret: find(f, "aws_secret_access_key")?.into(),
            token: find(f, "aws_session_token").map(SecretString::from),
        })
    })
}

/// What `aws configure export-credentials --format process` prints: keys, and when they end.
fn exported_keys(json: &[u8]) -> Option<(Keys, i64)> {
    let v: Value = serde_json::from_slice(json).ok()?;
    let text = |key: &str| v[key].as_str().map(String::from);
    let until = text("Expiration").and_then(|t| chrono::DateTime::parse_from_rfc3339(&t).ok());
    let keys = Keys {
        id: text("AccessKeyId")?,
        secret: text("SecretAccessKey")?.into(),
        token: text("SessionToken").map(SecretString::from),
    };
    Some((keys, until.map_or(i64::MAX, |t| t.timestamp())))
}

/// `profile`'s keys, and when they end (seconds since 1970): 0 for keys in the files, which are read each time.
pub async fn profile_keys(profile: &str) -> Result<(Keys, i64)> {
    let mut files = vec![];
    for (env, path) in [("AWS_SHARED_CREDENTIALS_FILE", "~/.aws/credentials"), ("AWS_CONFIG_FILE", "~/.aws/config")] {
        let path = std::env::var(env).unwrap_or_else(|_| path.into());
        files.push(tokio::fs::read_to_string(crate::connect::ssh::expand_home(&path)?).await.unwrap_or_default());
    }
    if let Some(keys) = kept_keys(&files, profile) {
        return Ok((keys, 0)); // read again for each request, since a tool may write new ones
    }
    // Roles, SSO and credential programs are the AWS CLI's to work out. The name goes in the environment, so the shell
    // reads nothing of it as code.
    let command = r#"aws configure export-credentials --format process --profile="$TABLEMINUS_AWS_PROFILE""#;
    let printed = crate::sql::db::run_shell(command, CONNECT_TIMEOUT, &[("TABLEMINUS_AWS_PROFILE", profile)])
        .await
        .map_err(|why| Error::Server {
            engine: "AWS",
            message: format!("no keys for the AWS profile {profile}: the AWS CLI (version 2.13 or later) {why}"),
        })?;
    exported_keys(&printed).ok_or(Error::Invalid("the AWS CLI printed no keys for this profile"))
}

/// The AWS service a database's host belongs to.
#[derive(Debug, PartialEq, Eq)]
enum Service<'h> {
    Rds,
    /// The cluster's name.
    Redshift(&'h str),
    /// The workgroup's name.
    Serverless(&'h str),
}

/// The service and region in a host such as `mydb.abc123.eu-north-1.rds.amazonaws.com`.
fn service_of(host: &str) -> Result<(Service<'_>, &str)> {
    const WHAT: Error = Error::Invalid(
        "AWS IAM sign-in needs the server's own AWS endpoint as the host, such as mydb.abc123.us-east-1.rds.amazonaws.com. \
         To reach it another way, connect over SSH",
    );
    let name = host.strip_suffix(".cn").unwrap_or(host).strip_suffix(".amazonaws.com").ok_or(WHAT)?;
    let labels: Vec<&str> = name.split('.').collect();
    let at = labels.iter().rposition(|l| matches!(*l, "rds" | "redshift" | "redshift-serverless")).ok_or(WHAT)?;
    let service = match labels[at] {
        "rds" => Service::Rds,
        "redshift" => Service::Redshift(labels[0]),
        _ => Service::Serverless(labels[0]),
    };
    // RDS in China puts the region after the service.
    let region = labels.get(at + 1).or_else(|| labels.get(at.checked_sub(1)?)).ok_or(WHAT)?;
    if at == 0 { Err(WHAT) } else { Ok((service, region)) }
}

/// The text of the first `<name>` element in `xml`, which AWS writes without attributes.
fn element(xml: &str, name: &str) -> Option<String> {
    let (_, rest) = xml.split_once(&format!("<{name}>"))?;
    let (text, _) = rest.split_once(&format!("</{name}>"))?;
    let plain = [("&lt;", "<"), ("&gt;", ">"), ("&quot;", "\""), ("&apos;", "'"), ("&#39;", "'"), ("&#34;", "\"")];
    let text = plain.iter().fold(text.to_string(), |t, (from, to)| t.replace(from, to));
    Some(text.replace("&amp;", "&")) // last, so an escaped & can't make another escape
}

/// A Redshift user and password for `service`, from its API at `api`. A cluster gives them for the database user
/// `user`; a serverless workgroup for the one that stands for the caller's IAM identity.
async fn redshift(
    api: &Endpoint,
    service: &Service<'_>,
    region: &str,
    user: &str,
    keys: &Keys,
) -> Result<(String, SecretString)> {
    let host = api.host_header();
    let refused = || api.error("the answer holds no password");
    if let Service::Serverless(workgroup) = service {
        let body = json!({ "workgroupName": workgroup }).to_string().into_bytes();
        let target = "RedshiftServerless.GetCredentials";
        let kind = "application/x-amz-json-1.1";
        let headers = sigv4::post_headers(&host, target, kind, keys, region, "redshift-serverless", &body)?;
        let (status, bytes) = api.post("/", &headers, body, MAX_ANSWER).await?;
        let mut answer = sigv4::answer(status, &bytes).map_err(|m| api.error(m))?;
        let mut take = |key: &str| if let Value::String(s) = answer[key].take() { Ok(s) } else { Err(refused()) };
        return Ok((take("dbUser")?, take("dbPassword")?.into()));
    }
    let Service::Redshift(cluster) = service else { return Err(refused()) };
    if user.is_empty() {
        return Err(Error::Invalid("enter the database user to sign in as"));
    }
    let body = format!(
        "Action=GetClusterCredentials&Version=2012-12-01&ClusterIdentifier={}&DbUser={}",
        sigv4::encode(cluster),
        sigv4::encode(user)
    )
    .into_bytes();
    let kind = "application/x-www-form-urlencoded; charset=utf-8";
    let mut headers = sigv4::post_headers(&host, "", kind, keys, region, "redshift", &body)?;
    headers.push((header::ACCEPT, HeaderValue::from_static("text/xml")));
    let (status, bytes) = api.post("/", &headers, body, MAX_ANSWER).await?;
    let xml = String::from_utf8_lossy(&bytes);
    if !(200..300).contains(&status) {
        return Err(api.error(element(&xml, "Message").unwrap_or_else(|| format!("status {status}"))));
    }
    let take = |name: &str| element(&xml, name).ok_or_else(refused);
    Ok((take("DbUser")?, take("DbPassword")?.into()))
}

/// What to sign in with now: `saved` with `url` as its address and `password`, unless the connection signs in with AWS
/// IAM. Then `password` is the secret access key (None with a profile), and what comes back has the user and password
/// it gives, TLS that is always on, and no more need of this.
pub async fn signed_in(
    saved: &Saved,
    url: &str,
    password: Option<SecretString>,
) -> Result<(Saved, Option<SecretString>)> {
    let mut saved = Saved { url: url.into(), ..saved.clone() };
    if saved.password_mode != PasswordMode::AwsIam {
        return Ok((saved, password));
    }
    let default_port = match saved.kind {
        Engine::Postgres => 5432,
        Engine::Mysql | Engine::Mariadb => 3306,
        _ => return Err(Error::Invalid("AWS IAM sign-in is for PostgreSQL, MySQL, MariaDB and Redshift on AWS")),
    };
    match saved.tls.mode {
        // The password would go in the clear, and AWS refuses such a sign-in anyway.
        TlsMode::Disable => {
            return Err(Error::Invalid("AWS IAM sign-in needs SSL; choose another SSL mode than Disable"));
        }
        TlsMode::Prefer => saved.tls.mode = TlsMode::Require,
        _ => {}
    }
    let mut u = url::Url::parse(url)?;
    let host = u.host_str().unwrap_or_default().to_ascii_lowercase();
    let (service, region) = service_of(&host)?;
    let id = saved.options.aws_key_id.trim();
    let keys = if id.is_empty() {
        let profile = Some(saved.options.aws_profile.trim()).filter(|p| !p.is_empty()).unwrap_or("default");
        profile_keys(profile).await?.0
    } else {
        let secret = password.filter(|s| !s.expose_secret().is_empty());
        let secret = secret.ok_or(Error::Invalid("enter the secret access key that goes with the access key ID"))?;
        Keys { id: id.into(), secret, token: None }
    };
    let user = crate::sql::driver::mssql::percent_decode(u.username());
    let password = if service == Service::Rds {
        let server = format!("{host}:{}", u.port().unwrap_or(default_port));
        SecretString::from(sigv4::rds_token(&server, &user, region, &keys, SystemTime::now()))
    } else {
        let name = if matches!(service, Service::Redshift(_)) { "redshift" } else { "redshift-serverless" };
        let cn = if host.strip_suffix(".cn").is_some() { ".cn" } else { "" };
        let api = format!("{name}.{region}.amazonaws.com{cn}");
        let api = Endpoint::new("AWS", &api, 443, https_connector(&Tls::default())?, None);
        let (user, password) = redshift(&api, &service, region, &user, &keys).await?;
        u.set_username(&user).map_err(|()| Error::Invalid("the address takes no user name"))?;
        saved.url = u.into();
        password
    };
    saved.options.cleartext_auth = true; // how MySQL takes the token; it goes over TLS
    saved.password_mode = PasswordMode::Keychain;
    Ok((saved, Some(password)))
}

#[cfg(test)]
mod tests {
    use super::{Keys, Service, element, exported_keys, kept_keys, redshift, service_of, signed_in};
    use crate::connect::store::Saved;
    use crate::connect::tls::TlsMode;
    use crate::sql::driver::http::Endpoint;
    use crate::sql::driver::snowflake::tests::serve;
    use secrecy::{ExposeSecret, SecretString};
    use serde_json::json;

    #[test]
    fn a_profile_should_give_its_own_keys_and_leave_the_rest_to_the_cli() {
        let credentials =
            "[default]\naws_access_key_id = A\naws_secret_access_key=S=1\n\n[temp]\naws_access_key_id=B\n\
                           aws_secret_access_key=T\naws_session_token = tok\n"
                .to_string();
        let config = "[default]\nregion = us-east-1\n[profile sso]\nsso_session = x\n[profile role]\nrole_arn = arn\n\
                      aws_access_key_id = no\naws_secret_access_key = no\n"
            .to_string();
        let files = [credentials, config];
        let keys = |profile| kept_keys(&files, profile);
        let first = keys("default").unwrap();
        assert_eq!((first.id.as_str(), first.secret.expose_secret(), first.token.is_none()), ("A", "S=1", true));
        assert_eq!(keys("temp").unwrap().token.unwrap().expose_secret(), "tok");
        assert!(keys("sso").is_none() && keys("role").is_none() && keys("other").is_none());

        let printed = br#"{"Version":1,"AccessKeyId":"A","SecretAccessKey":"S","SessionToken":"t","Expiration":"2026-01-01T00:00:00+00:00"}"#;
        let (keys, until) = exported_keys(printed).unwrap();
        assert_eq!((keys.id.as_str(), until), ("A", 1_767_225_600));
        assert!(exported_keys(b"{}").is_none());
    }

    #[test]
    fn a_host_should_name_its_service_and_region() {
        for (host, service, region) in [
            ("db.abc.eu-north-1.rds.amazonaws.com", Service::Rds, "eu-north-1"),
            ("c.cluster-ro-abc.us-east-1.rds.amazonaws.com", Service::Rds, "us-east-1"),
            ("db.abc.rds.cn-north-1.amazonaws.com.cn", Service::Rds, "cn-north-1"),
            ("wh.abc.us-west-2.redshift.amazonaws.com", Service::Redshift("wh"), "us-west-2"),
            ("wg.123456789012.us-east-2.redshift-serverless.amazonaws.com", Service::Serverless("wg"), "us-east-2"),
        ] {
            assert_eq!(service_of(host).unwrap(), (service, region), "{host}");
        }
        for host in ["127.0.0.1", "db.example.com", "x.us-east-1.rds.amazonaws.com.evil.com", "rds.amazonaws.com"] {
            assert!(service_of(host).is_err(), "{host}");
        }
    }

    fn saved(more: &serde_json::Value) -> Saved {
        let mut all = json!({
            "name": "a", "kind": "mysql", "url": "", "password_mode": "aws_iam", "options": { "aws_key_id": "AKID" },
        });
        all.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        serde_json::from_value(all).unwrap()
    }

    #[test]
    fn signing_in_to_rds_should_make_a_token_and_insist_on_tls() {
        tauri::async_runtime::block_on(async {
            let url = "mysql://jane%40x@db.abc.eu-north-1.rds.amazonaws.com/app";
            let secret = || Some(SecretString::from("secret".to_string()));
            let (s, token) = signed_in(&saved(&json!({})), url, secret()).await.unwrap();
            let token = token.unwrap().expose_secret().to_string();
            let start = "db.abc.eu-north-1.rds.amazonaws.com:3306/?Action=connect&DBUser=jane%40x&";
            assert!(token.starts_with(start) && token.contains("%2Feu-north-1%2Frds-db%2F"), "{token}");
            assert_eq!((s.url.as_str(), s.tls.mode, s.options.cleartext_auth), (url, TlsMode::Require, true));
            // What came back signs in as it is.
            let (_, again) = signed_in(&s, url, Some(token.clone().into())).await.unwrap();
            assert_eq!(again.unwrap().expose_secret(), token);

            let off = saved(&json!({ "tls": { "mode": "disable" } }));
            assert!(signed_in(&off, url, secret()).await.is_err(), "never in the clear");
            assert!(signed_in(&saved(&json!({})), url, None).await.is_err(), "no secret key");
            assert!(signed_in(&saved(&json!({ "kind": "mssql" })), url, secret()).await.is_err());
        });
    }

    #[test]
    fn redshift_should_give_the_user_and_password_to_sign_in_with() {
        tauri::async_runtime::block_on(async {
            let (port, seen) = serve(|_, body| {
                if body["workgroupName"] == "wg" {
                    return (200, br#"{"dbUser":"IAM:me","dbPassword":"p2"}"#.to_vec());
                }
                let xml = "<R><DbUser>IAM:ann</DbUser><DbPassword>a&lt;&amp;lt;</DbPassword></R>";
                (200, xml.as_bytes().to_vec())
            });
            let api = Endpoint::new("AWS", "127.0.0.1", port, None, None);
            let keys =
                Keys { id: "AKID".into(), secret: "s".to_string().into(), token: Some("tok".to_string().into()) };
            let (user, password) = redshift(&api, &Service::Redshift("wh"), "us-west-2", "ann", &keys).await.unwrap();
            assert_eq!((user.as_str(), password.expose_secret()), ("IAM:ann", "a<&lt;"));
            let (user, _) = redshift(&api, &Service::Serverless("wg"), "us-west-2", "", &keys).await.unwrap();
            assert_eq!(user, "IAM:me");
            let head = |n: usize| seen.lock().unwrap()[n].0.to_lowercase();
            assert!(head(0).contains("/us-west-2/redshift/aws4_request"), "{}", head(0));
            assert!(head(0).contains("x-amz-security-token: tok\r\n") && !head(0).contains("x-amz-target"));
            assert!(head(1).contains("x-amz-target: redshiftserverless.getcredentials\r\n"), "{}", head(1));

            let (port, _) =
                serve(|_, _| (404, b"<E><Code>ClusterNotFound</Code><Message>no wh</Message></E>".to_vec()));
            let api = Endpoint::new("AWS", "127.0.0.1", port, None, None);
            let err = redshift(&api, &Service::Redshift("wh"), "us-west-2", "ann", &keys).await.err().unwrap();
            assert!(err.to_string().contains("no wh"), "{err}");
            assert_eq!(element("<a>x</a>", "b"), None);
        });
    }
}
