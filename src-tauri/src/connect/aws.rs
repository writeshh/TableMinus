//! AWS access keys, from a profile of the AWS CLI.

use crate::error::{Error, Result};
pub use crate::nosql::dynamo::sigv4::Keys;
use crate::sql::db::CONNECT_TIMEOUT;
use secrecy::SecretString;
use serde_json::Value;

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

#[cfg(test)]
mod tests {
    use super::{exported_keys, kept_keys};
    use secrecy::ExposeSecret;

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
}
