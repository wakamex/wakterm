//! agy running out of quota, as its pane shows it.
//!
//! agy ends the turn with a warning such as "⚠ You've reached your Google AI
//! Ultra quota limit. Resets 4:51 PM." or "⚠ Individual quota reached. ...
//! Resets in 15h37m56s.", and records neither the failure nor the turn's end
//! in its transcript. With the first it also opens a menu under its input
//! box, whose preselected item buys credits and which stays open after the
//! quota has reset. Its process log names the failure too, but agys started
//! in the same second share one log, so only the pane tells whose it is.

use chrono::{DateTime, Duration, NaiveTime, TimeZone, Utc};
use wakterm_term::Line;

/// A quota warning that is the last thing above agy's input box.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Quota {
    /// The warning up to when the quota resets.
    pub summary: String,
    /// When agy says it resets: "4:51 PM", or "in 15h37m56s".
    pub resets: String,
    /// The index of the step that failed, which ends agy's error ID.
    pub failed_step: Option<u64>,
}

impl Quota {
    /// When the quota resets, for a warning that followed a step recorded
    /// at `failed_at`. agy gives a time of day without its date, to the
    /// minute, or how long is left. None for a wording not known.
    pub fn resets_at<Tz: TimeZone>(&self, failed_at: &DateTime<Tz>) -> Option<DateTime<Utc>> {
        if let Some(left) = self.resets.strip_prefix("in ") {
            return Some(failed_at.with_timezone(&Utc) + duration(left)?);
        }
        let time = NaiveTime::parse_from_str(&self.resets, "%I:%M %p").ok()?;
        let zone = failed_at.timezone();
        let today = failed_at.date_naive();
        [today, today.succ_opt()?].into_iter().find_map(|day| {
            // The quota resets within the minute named, so by its end.
            let at =
                zone.from_local_datetime(&day.and_time(time)).earliest()? + Duration::minutes(1);
            (at > *failed_at).then(|| at.with_timezone(&Utc))
        })
    }

    /// The warning for a person, with the date the quota resets when known.
    pub fn describe(&self, resets_at: Option<DateTime<Utc>>) -> String {
        let resets = match resets_at {
            Some(at) => at
                .with_timezone(&chrono::Local)
                .format("%b %-d at %-I:%M %p")
                .to_string(),
            None => self.resets.clone(),
        };
        format!("{} Resets {resets}.", self.summary)
    }
}

/// A duration as agy writes it, such as `15h37m56s`.
fn duration(text: &str) -> Option<Duration> {
    let mut total = Duration::zero();
    let mut digits = String::new();
    for c in text.chars() {
        if c.is_ascii_digit() {
            digits.push(c);
            continue;
        }
        let count: i64 = std::mem::take(&mut digits).parse().ok()?;
        total = total
            + match c {
                'd' => Duration::try_days(count)?,
                'h' => Duration::try_hours(count)?,
                'm' => Duration::try_minutes(count)?,
                's' => Duration::try_seconds(count)?,
                _ => return None,
            };
    }
    (digits.is_empty() && !text.is_empty()).then_some(total)
}

/// Reads the quota warning right above agy's input box. Anything agy or the
/// user wrote after a warning, such as the next message, hides it, except a
/// notice of agy's own, such as "⚠ Sign-in update needed".
pub fn warning(lines: &[Line]) -> Option<Quota> {
    let lines: Vec<String> = text(lines);
    let (prompt, _) = super::input_box_rows(&lines)?;
    let mut above = &lines[..prompt - 1];
    let block = loop {
        let start = above
            .iter()
            .rposition(|line| line.starts_with('\u{26a0}'))?;
        let block = &above[start..];
        // agy indents a notice's text under its title.
        let notice = !block[0].contains("quota")
            && block[1..]
                .iter()
                .all(|line| line.is_empty() || line.starts_with(' '));
        if !notice {
            break block;
        }
        above = &above[..start];
    };
    // agy wraps the warning to the pane.
    let warning = block.join(" ");
    let warning = warning
        .trim_start_matches(['\u{26a0}', '\u{fe0f}'])
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let (summary, rest) = warning.split_once(" Resets ")?;
    if !summary.contains("quota") {
        return None;
    }
    let (resets, rest) = rest.split_once('.')?;
    let rest = rest.trim();
    let (link, error_id) = match rest.split_once("Error ID:") {
        Some((link, id)) => (link.trim(), id.split_whitespace().collect::<String>()),
        None => (rest, String::new()),
    };
    if !(link.is_empty() || link.starts_with("Add AI credits:"))
        || !error_id.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
    {
        return None;
    }
    Some(Quota {
        summary: summary.to_string(),
        resets: resets.to_string(),
        failed_step: error_id
            .rsplit_once('-')
            .and_then(|(_, step)| step.parse().ok()),
    })
}

/// Whether agy's "Quota limit reached" menu is open under its input box.
/// Enter would take its selected item, which buys credits; Esc closes it.
pub fn menu_open(lines: &[Line]) -> bool {
    let lines = text(lines);
    let Some((_, end)) = super::input_box_rows(&lines) else {
        return false;
    };
    let below = &lines[end + 1..];
    below
        .iter()
        .any(|line| line.starts_with("Quota limit reached"))
        && below.iter().any(|line| line.contains("esc Close"))
}

fn text(lines: &[Line]) -> Vec<String> {
    lines
        .iter()
        .map(|line| line.as_str().trim_end().to_string())
        .collect()
}

#[cfg(test)]
mod test {
    use super::*;

    fn screen(text: &str) -> Vec<Line> {
        text.lines()
            .map(|line| Line::from_text(line, &Default::default(), 0, None))
            .collect()
    }

    const MENU: &str = include_str!("fixtures/agy-1.6.1-quota-menu.txt");

    #[test]
    fn the_menu_and_the_warning_above_it_are_read() {
        let lines = screen(MENU);
        assert!(menu_open(&lines));
        assert_eq!(
            warning(&lines),
            Some(Quota {
                summary: "You've reached your Google AI Ultra quota limit.".to_string(),
                resets: "4:51 PM".to_string(),
                failed_step: Some(12087),
            })
        );
        // Closed, the warning stays.
        let closed = MENU.split("Antigravity CLI").next().unwrap().to_string()
            + "? for shortcuts            auto";
        assert!(!menu_open(&screen(&closed)));
        assert_eq!(warning(&screen(&closed)), warning(&lines));
        // Text agy quotes in a reply is not the menu.
        assert!(!menu_open(&screen(
            "Quota limit reached\nesc Close\n────\n>\n────\n? for shortcuts"
        )));
    }

    #[test]
    fn a_wrapped_warning_is_read_until_something_follows_it() {
        let warned = "\
\u{26a0} Individual quota reached. Please upgrade your subscription
to increase your limits. Resets in 15h37m56s.
Error ID: 9f0cdbee-3c5c-4abf-a022-
439484f7e9fb-14983
";
        let boxed = "\n────────\n>\n────────\n? for shortcuts";
        let quota = warning(&screen(&format!("{warned}{boxed}"))).unwrap();
        assert_eq!(quota.resets, "in 15h37m56s");
        assert_eq!(quota.failed_step, Some(14983));
        let notice = format!(
            "{warned}\n\u{26a0} Sign-in update needed\n  \u{23bf}  Your sign-in is missing permissions.\n{boxed}"
        );
        assert_eq!(warning(&screen(&notice)), Some(quota));
        for later in [
            "> where are we at",
            "● Ran 3 commands",
            "Model set to Gemini 4 Argon",
        ] {
            let later = format!("{warned}\n{later}\n{boxed}");
            assert_eq!(warning(&screen(&later)), None, "{later}");
        }
    }

    #[test]
    fn a_reset_is_dated_from_the_step_that_failed() {
        let zone = chrono::FixedOffset::west_opt(5 * 3600).unwrap();
        let failed = zone.with_ymd_and_hms(2026, 12, 19, 13, 53, 24).unwrap();
        let resets = |resets: &str| {
            Quota {
                summary: String::new(),
                resets: resets.to_string(),
                failed_step: None,
            }
            .resets_at(&failed)
            .map(|at| at.with_timezone(&zone).format("%d %H:%M:%S").to_string())
        };
        // One failure, which agy put both ways.
        assert_eq!(resets("in 2h58m19s").as_deref(), Some("19 16:51:43"));
        assert_eq!(resets("4:51 PM").as_deref(), Some("19 16:52:00"));
        // A time already past is tomorrow's.
        assert_eq!(resets("1:05 AM").as_deref(), Some("20 01:06:00"));
        assert_eq!(resets("in 6d5h").as_deref(), Some("25 18:53:24"));
        assert_eq!(resets("on Monday"), None);
        assert_eq!(resets("in a while"), None);
    }
}
