use chrono::{DateTime, Utc};

use crate::domain::IssueId;

/// Whether a release published at `released_at` has a fix that was first published at `fixed_at`, assuming that every
/// release published after the fix has it too.
pub fn release_has_fix(released_at: DateTime<Utc>, fixed_at: DateTime<Utc>) -> bool {
    released_at >= fixed_at
}

/// What becomes of a crash report whose stack signature is on reports of other issues.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SignatureMatch {
    /// It is linked to the one open issue with its signature.
    Open(IssueId),
    /// It is linked to the one resolved issue with its signature, whose fix its release predates.
    Fixed(IssueId),
    /// It stays in triage: its release has the fix of the one resolved issue with its signature.
    PossibleRegression(IssueId),
    /// It stays in triage: no issue matches, or more than one does, or its version isn't a listed release.
    None,
}

impl SignatureMatch {
    /// `open` are the open issues with the signature, and `fixed` the resolved issues with it that name the release with
    /// their fix, with when that was published. `released_at` is when the report's release was published, if it is
    /// listed. An open issue is preferred, since the crash is still being worked on there.
    pub fn of(open: &[IssueId], fixed: &[(IssueId, DateTime<Utc>)], released_at: Option<DateTime<Utc>>) -> Self {
        match (open, fixed) {
            ([issue], _) => Self::Open(*issue),
            ([], [(issue, fixed_at)]) => match released_at {
                Some(released_at) if release_has_fix(released_at, *fixed_at) => Self::PossibleRegression(*issue),
                Some(_) => Self::Fixed(*issue),
                None => Self::None,
            },
            _ => Self::None,
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    fn day(day: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, day, 12, 0, 0).unwrap()
    }

    #[test]
    fn a_report_from_before_the_fix_is_linked_and_a_later_one_is_flagged() {
        let open = IssueId::new();
        let fixed = IssueId::new();
        let fixed_in = [(fixed, day(28))];

        assert_eq!(
            SignatureMatch::of(&[], &fixed_in, Some(day(26))),
            SignatureMatch::Fixed(fixed)
        );
        assert_eq!(
            SignatureMatch::of(&[], &fixed_in, Some(day(28))),
            SignatureMatch::PossibleRegression(fixed)
        );
        assert_eq!(
            SignatureMatch::of(&[], &fixed_in, Some(day(30))),
            SignatureMatch::PossibleRegression(fixed)
        );
        assert_eq!(SignatureMatch::of(&[], &fixed_in, None), SignatureMatch::None);

        // An open issue is preferred over a resolved one, and two of either are ambiguous.
        assert_eq!(
            SignatureMatch::of(&[open], &fixed_in, Some(day(26))),
            SignatureMatch::Open(open)
        );
        assert_eq!(
            SignatureMatch::of(&[open, IssueId::new()], &fixed_in, Some(day(26))),
            SignatureMatch::None
        );
        assert_eq!(
            SignatureMatch::of(&[], &[fixed_in[0], (IssueId::new(), day(30))], Some(day(26))),
            SignatureMatch::None
        );
    }
}
