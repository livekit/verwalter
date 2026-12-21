//! `verwalter token`: a token of the GitHub App from a token broker.
//! The App key is in no repository. The broker holds it, and gives a
//! workflow job an installation token for its own repository.
//!
//! 1. Ask GitHub for the OIDC token of the job, with the broker URL as
//!    the audience. It names the repository, the branch, the workflow
//!    file and the event.
//! 2. `POST <broker URL>` with `Authorization: Bearer <OIDC token>`.
//! 3. The broker checks the token against its policy and answers
//!    `{"token": "<installation token>"}`, or with a status that is not
//!    2xx and the reason in the body.

use std::{
    io::Write,
    process::{Command, Stdio},
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;

/// One request: method, URL and bearer token. Answers the status and the
/// body. Injected so tests need no network.
pub type Http<'a> = &'a dyn Fn(&str, &str, &str) -> Result<(u16, String)>;

/// `oidc` is `ACTIONS_ID_TOKEN_REQUEST_URL` and
/// `ACTIONS_ID_TOKEN_REQUEST_TOKEN`: a job has both only with
/// `id-token: write`.
pub fn token(broker: &str, oidc: Option<(String, String)>, http: Http) -> Result<String> {
    let Some((url, runtime)) = oidc else {
        bail!("the job has no OIDC token: add `id-token: write` to the permissions of the job");
    };
    let (status, body) = http(
        "GET",
        &format!("{url}&audience={}", encode(broker)),
        &runtime,
    )?;
    ensure!(
        status == 200,
        "GitHub answered {status} for the OIDC token: {body}"
    );
    let oidc = field(&body, "value").context("GitHub answered without an OIDC token")?;
    let (status, body) = http("POST", broker, &oidc)?;
    ensure!(
        (200..300).contains(&status),
        "the broker refused the request ({status}): {}",
        body.trim()
    );
    field(&body, "token").context("the broker answered without a token")
}

fn field(body: &str, name: &str) -> Option<String> {
    let value = serde_json::from_str::<Value>(body).ok()?;
    Some(value[name].as_str().filter(|s| !s.is_empty())?.to_string())
}

/// Percent-encoding of a query value.
fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// `curl` on the machine. The header goes through stdin: an argument is
/// visible to every process on the runner.
pub fn curl(method: &str, url: &str, bearer: &str) -> Result<(u16, String)> {
    let mut child = Command::new("curl")
        .args(["-sS", "-X", method, "-H", "@-", "--max-time", "30"])
        .args(["-w", "\n%{http_code}", url])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("curl (is curl installed?)")?;
    let mut stdin = child.stdin.take().context("curl stdin")?;
    writeln!(stdin, "Authorization: Bearer {bearer}")?;
    drop(stdin);
    let out = child.wait_with_output()?;
    ensure!(
        out.status.success(),
        "curl {url}: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    let text = String::from_utf8_lossy(&out.stdout);
    let (body, status) = text.rsplit_once('\n').context("curl printed no status")?;
    Ok((status.trim().parse()?, body.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const BROKER: &str = "https://broker.example/token";

    fn oidc() -> Option<(String, String)> {
        Some(("https://gh.example/oidc?v=2".into(), "runtime".into()))
    }

    #[test]
    fn exchanges_the_oidc_token_for_the_app_token() {
        let seen = RefCell::new(Vec::new());
        let http = |method: &str, url: &str, bearer: &str| {
            seen.borrow_mut().push(format!("{method} {url} {bearer}"));
            Ok(match method {
                "GET" => (200, r#"{"value":"oidc"}"#.to_string()),
                _ => (200, r#"{"token":"ghs_1"}"#.to_string()),
            })
        };
        assert_eq!(token(BROKER, oidc(), &http).unwrap(), "ghs_1");
        assert_eq!(
            *seen.borrow(),
            [
                // The audience is the broker URL: a token that a job made
                // for another service does not pass.
                "GET https://gh.example/oidc?v=2&audience=https%3A%2F%2Fbroker.example%2Ftoken runtime",
                "POST https://broker.example/token oidc",
            ]
        );
    }

    #[test]
    fn a_refusal_shows_the_reason_of_the_broker() {
        let http = |method: &str, _: &str, _: &str| {
            Ok(match method {
                "GET" => (200, r#"{"value":"oidc"}"#.to_string()),
                _ => (403, "the branch is not protected\n".to_string()),
            })
        };
        let err = token(BROKER, oidc(), &http).unwrap_err().to_string();
        assert_eq!(
            err,
            "the broker refused the request (403): the branch is not protected"
        );
    }

    #[test]
    fn an_answer_without_a_token_is_an_error() {
        for answer in ["{}", r#"{"token":""}"#, "not json"] {
            let http = |method: &str, _: &str, _: &str| {
                Ok(match method {
                    "GET" => (200, r#"{"value":"oidc"}"#.to_string()),
                    _ => (200, answer.to_string()),
                })
            };
            let err = token(BROKER, oidc(), &http).unwrap_err().to_string();
            assert_eq!(err, "the broker answered without a token");
        }
    }

    #[test]
    fn a_job_without_id_token_permission_gets_the_fix() {
        let http = |_: &str, _: &str, _: &str| panic!("no request");
        let err = token(BROKER, None, &http).unwrap_err().to_string();
        assert!(err.contains("id-token: write"), "{err}");
    }
}
