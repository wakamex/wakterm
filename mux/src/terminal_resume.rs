//! OSC 7577, a program's signed report of the session it shows. A terminal
//! gives the program a secret in `OSC7577_TOKEN` when it starts it, and the
//! program writes `ESC ] 7577 ; <body> :mac=<hex> ESC \`, where the hex is
//! the SHA-256 of `<body>:<token>`. Codex writes one whenever the chat it
//! shows changes, and keeps the token from the tools it runs, so a report
//! that verifies came from Codex itself. Pi writes one too, whenever the
//! command that starts it again with its session changes.
//!
//! The body is `pid=<pid>:time=<unix seconds>:`, then either
//! `argv=<base64 args, comma separated>[:cwd=<base64 path>]`, the command
//! that resumes the chat (for Codex the executable, `resume`, the thread ID,
//! and perhaps `--no-daemon`; for Pi `pi`, the options that restrict or
//! extend it and `--session` with the session's ID or file), or `clear=1`
//! when no chat can be resumed. A body may end with `:thread=<uuid>`, the thread shown, even one that cannot be
//! resumed yet, such as a new chat before it is saved.

use base64::Engine;
use sha2::{Digest, Sha256};

/// The environment variable that gives a program its token.
pub const TOKEN_ENV: &str = "OSC7577_TOKEN";

/// A verified report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResumeReport {
    /// The reporting process.
    pub pid: u32,
    /// The thread the resume command names, when one can be resumed.
    pub resumable_thread: Option<String>,
    /// The thread shown, when the program reports it.
    pub shown_thread: Option<String>,
    /// The command that resumes what the program shows, empty when nothing
    /// can be resumed, and the folder to run it in.
    pub argv: Vec<String>,
    pub cwd: Option<String>,
}

impl ResumeReport {
    /// The thread the program shows: the one it names as shown, else the
    /// one it would resume.
    pub fn thread(&self) -> Option<&str> {
        self.shown_thread
            .as_deref()
            .or(self.resumable_thread.as_deref())
    }
}

/// A new token: 64 random characters of `[0-9a-f]`.
pub fn new_token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

/// The report `payload`, the text after `7577;`, when its signature matches
/// `token`; None for a report that does not verify or cannot be read.
pub fn verify(payload: &str, token: &str) -> Option<ResumeReport> {
    let (body, mac) = payload.rsplit_once(":mac=")?;
    let expected = format!(
        "{:x}",
        Sha256::new_with_prefix(body)
            .chain_update(b":")
            .chain_update(token)
            .finalize()
    );
    // Compared in full whatever differs first, so the time taken says
    // nothing about the token.
    if expected.len() != mac.len()
        || expected
            .bytes()
            .zip(mac.bytes())
            .fold(0, |differs, (a, b)| differs | (a ^ b))
            != 0
    {
        return None;
    }
    let mut report = ResumeReport {
        pid: 0,
        resumable_thread: None,
        shown_thread: None,
        argv: Vec::new(),
        cwd: None,
    };
    let decode = |arg: &str| {
        base64::engine::general_purpose::STANDARD
            .decode(arg)
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
    };
    let mut pid = None;
    for field in body.split(':') {
        let (key, value) = field.split_once('=')?;
        match key {
            "pid" => pid = value.parse().ok(),
            "argv" => {
                let args = value.split(',').map(decode).collect::<Option<Vec<_>>>()?;
                if args.get(1).map(String::as_str) == Some("resume") {
                    report.resumable_thread = args.get(2).cloned();
                }
                report.argv = args;
            }
            "cwd" => report.cwd = decode(value),
            "thread" => report.shown_thread = Some(value.to_string()),
            _ => {}
        }
    }
    report.pid = pid?;
    Some(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "abcdefghijklmnopqrstuvwxyz_0123456789";

    /// A report signed as Codex signs it.
    fn signed(body: &str) -> String {
        let mac = Sha256::new_with_prefix(body)
            .chain_update(b":")
            .chain_update(TOKEN)
            .finalize();
        format!("{body}:mac={mac:x}")
    }

    fn b64(text: &str) -> String {
        base64::engine::general_purpose::STANDARD.encode(text)
    }

    #[test]
    fn a_signed_report_names_the_thread_shown() {
        let thread = "01a27244-7044-7823-86ef-6b09929cf664";
        let resumable = format!(
            "pid=2552570:time=1797213417:argv={},{},{}:cwd={}",
            b64("/usr/local/sbin/codex"),
            b64("resume"),
            b64(thread),
            b64("/code/qmath")
        );
        let report = verify(&signed(&resumable), TOKEN).unwrap();
        assert_eq!(report.pid, 2552570);
        assert_eq!(report.thread(), Some(thread));
        assert_eq!(report.argv, ["/usr/local/sbin/codex", "resume", thread]);
        assert_eq!(report.cwd.as_deref(), Some("/code/qmath"));

        // A side view inside a resumable chat names the thread shown.
        let side = "01a27244-0000-7000-8000-000000000001";
        let report = verify(&signed(&format!("{resumable}:thread={side}")), TOKEN).unwrap();
        assert_eq!(report.resumable_thread.as_deref(), Some(thread));
        assert_eq!(report.thread(), Some(side));

        // A new chat before it is saved, and a blank one.
        let report = verify(
            &signed(&format!("pid=7:time=1:clear=1:thread={side}")),
            TOKEN,
        )
        .unwrap();
        assert_eq!(report.thread(), Some(side));
        let blank = verify(&signed("pid=7:time=1:clear=1"), TOKEN).unwrap();
        assert_eq!(blank.thread(), None);
        assert!(blank.argv.is_empty());
    }

    #[test]
    fn a_report_that_does_not_verify_is_dropped() {
        let report = signed("pid=7:time=1:clear=1:thread=a");
        assert!(verify(&report, "another-token-of-enough-length").is_none());
        assert!(verify(&report.replace("pid=7", "pid=8"), TOKEN).is_none());
        assert!(verify("pid=7:time=1:clear=1", TOKEN).is_none());
        // Signed but unreadable, as with no process.
        assert!(verify(&signed("time=1:clear=1"), TOKEN).is_none());
        assert_eq!(new_token().len(), 64);
        assert_ne!(new_token(), new_token());
    }
}
