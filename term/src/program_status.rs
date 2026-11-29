//! A program's own report of its state, sent as OSC 7501: `ESC ] 7501 ;`,
//! then `key=value` pairs joined by `;`, then BEL or ST. The Antigravity CLI
//! (agy) sends one at each change of state, such as when a turn starts or a
//! permission prompt opens, once the terminal answers its query
//! `ESC ] 7501 ; ?` with an OSC 7501 whose payload starts with `?`.
//!
//! Keys: `state` (`working`, `blocked`, `idle`, `done`, `error`, or `clear`,
//! which ends the report), `kind` with `blocked` (`permission`, `question`
//! or `auth`), and `title` and `msg`, base64 encoded, which name what blocks
//! the program, such as "Approve" and the command it asks to run.

use base64::Engine;

/// The sequence answering a program's OSC 7501 query.
pub const QUERY_ANSWER: &[u8] = b"\x1b]7501;?\x07";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProgramStatus {
    pub state: String,
    /// What blocks the program, with the `blocked` state.
    pub kind: Option<String>,
    pub title: Option<String>,
    pub message: Option<String>,
}

impl ProgramStatus {
    /// Whether the program waits on the user, such as for a permission.
    pub fn blocked(&self) -> bool {
        self.state == "blocked"
    }
}

/// What an OSC 7501 sequence, as its `;`-separated parameters after `7501`,
/// says: a query, a report, or that the report ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProgramStatusSequence {
    Query,
    Report(ProgramStatus),
    Cleared,
}

pub fn parse(params: &[&[u8]]) -> Option<ProgramStatusSequence> {
    if params.first().is_some_and(|first| first.starts_with(b"?")) {
        return Some(ProgramStatusSequence::Query);
    }
    let text = |value: &[u8]| String::from_utf8_lossy(value).into_owned();
    let decoded = |value: &[u8]| {
        base64::engine::general_purpose::STANDARD
            .decode(value)
            .ok()
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
    };
    let mut status = ProgramStatus::default();
    for param in params {
        let Some(split) = param.iter().position(|&byte| byte == b'=') else {
            continue;
        };
        let (key, value) = (&param[..split], &param[split + 1..]);
        match key {
            b"state" => status.state = text(value),
            b"kind" => status.kind = Some(text(value)),
            b"title" => status.title = decoded(value),
            b"msg" => status.message = decoded(value),
            _ => {}
        }
    }
    match status.state.as_str() {
        "" => None,
        "clear" => Some(ProgramStatusSequence::Cleared),
        _ => Some(ProgramStatusSequence::Report(status)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_query_a_report_and_a_clear() {
        assert_eq!(parse(&[b"?"]), Some(ProgramStatusSequence::Query));
        let encode = |text: &str| base64::engine::general_purpose::STANDARD.encode(text);
        let title = format!("title={}", encode("Approve"));
        let msg = format!("msg={}", encode("ls -la /tmp"));
        let report = [
            b"state=blocked".as_slice(),
            b"id=7",
            b"kind=permission",
            title.as_bytes(),
            msg.as_bytes(),
        ];
        assert_eq!(
            parse(&report),
            Some(ProgramStatusSequence::Report(ProgramStatus {
                state: "blocked".into(),
                kind: Some("permission".into()),
                title: Some("Approve".into()),
                message: Some("ls -la /tmp".into()),
            }))
        );
        assert_eq!(
            parse(&[b"state=clear"]),
            Some(ProgramStatusSequence::Cleared)
        );
        assert_eq!(parse(&[b"progress=3"]), None);
    }
}
