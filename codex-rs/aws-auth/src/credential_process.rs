use std::env;
use std::fmt;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::SystemTime;

use aws_credential_types::Credentials;
use aws_credential_types::provider::ProvideCredentials;
use aws_credential_types::provider::error::CredentialsError;
use aws_credential_types::provider::future;
use chrono::DateTime;
use serde::Deserialize;
use tokio::io::AsyncBufReadExt;
use tokio::io::BufReader;
use tokio::process::Command;

use crate::AwsAuthEvent;
use crate::AwsAuthEventSink;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CredentialProcessProfile {
    pub(crate) profile: String,
    pub(crate) command: String,
}

#[derive(Clone)]
pub(crate) struct CodexCredentialProcessProvider {
    profile: String,
    command: String,
    events: Option<AwsAuthEventSink>,
}

impl fmt::Debug for CodexCredentialProcessProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodexCredentialProcessProvider")
            .field("profile", &self.profile)
            .field("command", &redacted_command_display(&self.command))
            .finish_non_exhaustive()
    }
}

impl CodexCredentialProcessProvider {
    pub(crate) fn new(
        profile: String,
        command: String,
        events: Option<AwsAuthEventSink>,
    ) -> Self {
        Self {
            profile,
            command,
            events,
        }
    }

    async fn credentials(&self) -> aws_credential_types::provider::Result {
        emit(
            &self.events,
            AwsAuthEvent::CredentialProcessStarted {
                profile: self.profile.clone(),
                command_display: redacted_command_display(&self.command),
            },
        );

        let mut command = shell_command(&self.command);
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = command.spawn().map_err(|err| {
            CredentialsError::provider_error(format!(
                "Error retrieving credentials from external process: {err}"
            ))
        })?;

        let stderr = child.stderr.take().ok_or_else(|| {
            CredentialsError::provider_error("credential process stderr was not captured")
        })?;
        let profile = self.profile.clone();
        let events = self.events.clone();
        let stderr_task = tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Some(line) = lines.next_line().await? {
                if let Some(line) = stderr_line_for_ui(&line) {
                    emit(
                        &events,
                        AwsAuthEvent::CredentialProcessStderrLine {
                            profile: profile.clone(),
                            line,
                        },
                    );
                }
            }
            Ok::<_, std::io::Error>(())
        });

        let output = child.wait_with_output().await.map_err(|err| {
            CredentialsError::provider_error(format!(
                "Error retrieving credentials from external process: {err}"
            ))
        })?;

        match stderr_task.await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                return Err(CredentialsError::provider_error(format!(
                    "Error reading credential process stderr: {err}"
                )));
            }
            Err(err) => {
                return Err(CredentialsError::provider_error(format!(
                    "Error reading credential process stderr: {err}"
                )));
            }
        }

        if !output.status.success() {
            return Err(CredentialsError::provider_error(format!(
                "Error retrieving credentials: external process exited with code {}",
                output.status
            )));
        }

        let stdout = std::str::from_utf8(&output.stdout).map_err(|err| {
            CredentialsError::provider_error(format!(
                "Error retrieving credentials from external process: could not decode output as UTF-8: {err}"
            ))
        })?;
        parse_credential_process_stdout(stdout)
            .map_err(|err| CredentialsError::provider_error(format!(
                "Error retrieving credentials from external process, could not parse response: {err}"
            )))
    }
}

impl ProvideCredentials for CodexCredentialProcessProvider {
    fn provide_credentials<'a>(&'a self) -> future::ProvideCredentials<'a>
    where
        Self: 'a,
    {
        future::ProvideCredentials::new(self.credentials())
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct CredentialProcessJson {
    version: i64,
    access_key_id: String,
    secret_access_key: String,
    session_token: Option<String>,
    expiration: Option<String>,
}

pub(crate) fn parse_credential_process_stdout(stdout: &str) -> Result<Credentials, String> {
    let parsed: CredentialProcessJson =
        serde_json::from_str(stdout).map_err(|err| err.to_string())?;
    if parsed.version != 1 {
        return Err(format!("unsupported Version {}", parsed.version));
    }
    if parsed.access_key_id.trim().is_empty() {
        return Err("missing AccessKeyId".to_string());
    }
    if parsed.secret_access_key.trim().is_empty() {
        return Err("missing SecretAccessKey".to_string());
    }

    let expiration = parsed
        .expiration
        .as_deref()
        .map(parse_expiration)
        .transpose()?;
    Ok(Credentials::new(
        parsed.access_key_id,
        parsed.secret_access_key,
        parsed.session_token,
        expiration,
        "CodexCredentialProcess",
    ))
}

fn parse_expiration(expiration: &str) -> Result<SystemTime, String> {
    DateTime::parse_from_rfc3339(expiration)
        .map(SystemTime::from)
        .map_err(|err| format!("invalid Expiration: {err}"))
}

pub(crate) fn find_credential_process_profile(
    profile: &str,
) -> Result<Option<CredentialProcessProfile>, String> {
    let Some(path) = aws_config_file_path() else {
        return Ok(None);
    };
    let contents = match std::fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(format!(
                "failed to read AWS config file `{}`: {err}",
                path.display()
            ));
        }
    };
    Ok(credential_process_from_config(profile, &contents).map(|command| {
        CredentialProcessProfile {
            profile: profile.to_string(),
            command,
        }
    }))
}

fn aws_config_file_path() -> Option<PathBuf> {
    if let Some(path) = env::var_os("AWS_CONFIG_FILE")
        && !path.is_empty()
    {
        return Some(PathBuf::from(path));
    }
    home_dir().map(|home| home.join(".aws").join("config"))
}

fn home_dir() -> Option<PathBuf> {
    env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("USERPROFILE")
                .filter(|home| !home.is_empty())
                .map(PathBuf::from)
        })
}

pub(crate) fn credential_process_from_config(profile: &str, contents: &str) -> Option<String> {
    let wanted_section = if profile == "default" {
        "default".to_string()
    } else {
        format!("profile {profile}")
    };
    let mut in_profile = false;

    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let section = line
                .trim_start_matches('[')
                .trim_end_matches(']')
                .trim()
                .to_string();
            in_profile = section == wanted_section;
            continue;
        }
        if !in_profile {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() == "credential_process" {
            let value = strip_inline_comment(value.trim());
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }

    None
}

fn strip_inline_comment(value: &str) -> &str {
    let Some(index) = value.find(" #").or_else(|| value.find(" ;")) else {
        return value;
    };
    value[..index].trim_end()
}

fn shell_command(command: &str) -> Command {
    if cfg!(windows) {
        let mut shell = Command::new("cmd.exe");
        shell.args(["/C", command]);
        shell
    } else {
        let mut shell = Command::new("sh");
        shell.args(["-c", command]);
        shell
    }
}

fn redacted_command_display(command: &str) -> String {
    let parts = shlex::split(command).unwrap_or_else(|| vec![command.to_string()]);
    let display = parts
        .into_iter()
        .take(2)
        .collect::<Vec<String>>()
        .join(" ");
    if display.is_empty() {
        "<empty credential_process>".to_string()
    } else {
        display
    }
}

fn stderr_line_for_ui(line: &str) -> Option<String> {
    let sanitized = sanitize_stderr_line(line);
    let lower = sanitized.to_ascii_lowercase();
    let should_surface = lower.contains("http://")
        || lower.contains("https://")
        || lower.contains("login")
        || lower.contains("sign in")
        || lower.contains("authenticat")
        || lower.contains("opening browser")
        || lower.contains("credential");
    if should_surface && !lower.contains("callback") {
        Some(truncate_line(sanitized))
    } else {
        None
    }
}

fn sanitize_stderr_line(line: &str) -> String {
    line.split_whitespace()
        .map(redact_sensitive_word)
        .collect::<Vec<String>>()
        .join(" ")
}

fn redact_sensitive_word(word: &str) -> String {
    let trimmed = word.trim_matches(|ch: char| !ch.is_ascii_alphanumeric());
    if is_aws_access_key_id(trimmed) || is_long_secret_like_token(trimmed) {
        word.replace(trimmed, "[redacted]")
    } else {
        word.to_string()
    }
}

fn is_aws_access_key_id(value: &str) -> bool {
    value.len() == 20
        && (value.starts_with("AKIA") || value.starts_with("ASIA"))
        && value.chars().all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit())
}

fn is_long_secret_like_token(value: &str) -> bool {
    value.len() >= 64
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '/' | '=' | '_' | '-'))
}

fn truncate_line(line: String) -> String {
    const MAX_LEN: usize = 500;
    if line.len() <= MAX_LEN {
        return line;
    }
    let mut truncated = line
        .char_indices()
        .take_while(|(index, _)| *index < MAX_LEN)
        .map(|(_, ch)| ch)
        .collect::<String>();
    truncated.push_str("...");
    truncated
}

fn emit(events: &Option<Arc<dyn Fn(AwsAuthEvent) + Send + Sync>>, event: AwsAuthEvent) {
    if let Some(events) = events {
        events(event);
    }
}

pub(crate) fn env_credentials_present() -> bool {
    env_var_present("AWS_ACCESS_KEY_ID") && env_var_present("AWS_SECRET_ACCESS_KEY")
}

fn env_var_present(name: &str) -> bool {
    env::var(name)
        .ok()
        .is_some_and(|value| !value.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use aws_credential_types::provider::ProvideCredentials;
    use pretty_assertions::assert_eq;
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn detects_credential_process_for_profile() {
        let contents = r#"
            [default]
            credential_process = echo default

            [profile fakeorg-bedrock]
            region = us-east-1
            credential_process = /tmp/provider --profile fakeorg-bedrock # comment
        "#;

        assert_eq!(
            credential_process_from_config("fakeorg-bedrock", contents),
            Some("/tmp/provider --profile fakeorg-bedrock".to_string())
        );
        assert_eq!(
            credential_process_from_config("default", contents),
            Some("echo default".to_string())
        );
    }

    #[test]
    fn parses_credential_process_stdout() {
        let credentials = parse_credential_process_stdout(
            r#"{
                "Version": 1,
                "AccessKeyId": "ASIARTESTID",
                "SecretAccessKey": "TESTSECRETKEY",
                "SessionToken": "TESTSESSIONTOKEN",
                "Expiration": "2022-05-02T18:36:00+00:00"
            }"#,
        )
        .expect("valid credential process JSON");

        assert_eq!(credentials.access_key_id(), "ASIARTESTID");
        assert_eq!(credentials.secret_access_key(), "TESTSECRETKEY");
        assert_eq!(credentials.session_token(), Some("TESTSESSIONTOKEN"));
        assert!(credentials.expiry().is_some());
    }

    #[test]
    fn rejects_invalid_credential_process_stdout() {
        let error = parse_credential_process_stdout(
            r#"{"Version": 2, "AccessKeyId": "id", "SecretAccessKey": "secret"}"#,
        )
        .expect_err("unsupported version should fail");

        assert_eq!(error, "unsupported Version 2");
    }

    #[test]
    fn filters_and_sanitizes_stderr_lines() {
        assert_eq!(
            stderr_line_for_ui(
                "Debug: If browser doesn't open, visit: https://auth.example.com/oauth2/authorize?client_id=abc"
            ),
            Some(
                "Debug: If browser doesn't open, visit: https://auth.example.com/oauth2/authorize?client_id=abc"
                    .to_string()
            )
        );
        assert_eq!(
            stderr_line_for_ui(
                "Debug: Received callback request: /callback?code=very-secret-code"
            ),
            None
        );
        assert_eq!(
            stderr_line_for_ui("SecretAccessKey wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY"),
            None
        );
        assert_eq!(
            stderr_line_for_ui("Credentials AccessKeyId AKIA1234567890ABCDEF"),
            Some("Credentials AccessKeyId [redacted]".to_string())
        );
    }

    #[tokio::test]
    async fn runs_credential_process_and_emits_stderr_without_stdout() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink_events = Arc::clone(&events);
        let sink: AwsAuthEventSink = Arc::new(move |event| {
            sink_events.lock().expect("events mutex").push(event);
        });
        let command = "printf 'Debug: visit https://auth.example.com/login\\n' >&2; printf '{\"Version\":1,\"AccessKeyId\":\"ASIARTESTID\",\"SecretAccessKey\":\"TESTSECRETKEY\",\"SessionToken\":\"TESTSESSIONTOKEN\"}'".to_string();

        let provider = CodexCredentialProcessProvider::new(
            "fakeorg-bedrock".to_string(),
            command,
            Some(sink),
        );
        let credentials = provider
            .provide_credentials()
            .await
            .expect("credential process should return credentials");

        assert_eq!(credentials.access_key_id(), "ASIARTESTID");
        let events = events.lock().expect("events mutex").clone();
        assert_eq!(
            events,
            vec![
                AwsAuthEvent::CredentialProcessStarted {
                    profile: "fakeorg-bedrock".to_string(),
                    command_display: "printf Debug: visit https://auth.example.com/login\\n"
                        .to_string(),
                },
                AwsAuthEvent::CredentialProcessStderrLine {
                    profile: "fakeorg-bedrock".to_string(),
                    line: "Debug: visit https://auth.example.com/login".to_string(),
                },
            ]
        );
        assert!(
            !events.iter().any(|event| {
                matches!(
                    event,
                    AwsAuthEvent::CredentialProcessStderrLine { line, .. }
                        if line.contains("ASIARTESTID")
                )
            })
        );
    }

    #[test]
    fn finds_profile_from_aws_config_file() {
        let temp_dir = TempDir::new().expect("temp dir");
        let config_path = temp_dir.path().join("config");
        std::fs::write(
            &config_path,
            "[profile fakeorg-bedrock]\ncredential_process = echo creds\n",
        )
        .expect("write config");
        let _guard = EnvGuard::set("AWS_CONFIG_FILE", config_path.to_string_lossy().as_ref());

        assert_eq!(
            find_credential_process_profile("fakeorg-bedrock")
                .expect("config read")
                .expect("profile"),
            CredentialProcessProfile {
                profile: "fakeorg-bedrock".to_string(),
                command: "echo creds".to_string(),
            }
        );
    }

    struct EnvGuard {
        name: &'static str,
        previous: Option<String>,
    }

    impl EnvGuard {
        fn set(name: &'static str, value: &str) -> Self {
            let previous = env::var(name).ok();
            unsafe {
                env::set_var(name, value);
            }
            Self { name, previous }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            unsafe {
                if let Some(previous) = &self.previous {
                    env::set_var(self.name, previous);
                } else {
                    env::remove_var(self.name);
                }
            }
        }
    }
}
