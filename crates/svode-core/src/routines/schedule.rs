use std::str::FromStr;

use chrono::{DateTime, LocalResult, NaiveDateTime, TimeDelta, TimeZone, Utc};
use chrono_tz::Tz;
use croner::Cron;

use super::model::{
    MissedRuns, RoutineExecutionTrigger, RoutineSkipReason, RoutineSkipRecord, RoutineTimeBasis,
};

const LIVE_SLOT_TOLERANCE_SECONDS: i64 = 90;
const DST_GAP_SEARCH_MINUTES: i64 = 180;
pub(super) const NOMINAL_FORMAT: &str = "%Y-%m-%dT%H:%M";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleOccurrence {
    pub due_at: DateTime<Utc>,
    pub nominal_civil_time: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleEvaluation {
    pub due: Option<ScheduleOccurrence>,
    pub had_occurrence: bool,
    pub next_at: DateTime<Utc>,
    pub latest_policy_skip: Option<RoutineSkipRecord>,
    latest_occurrence: Option<ScheduleOccurrence>,
}

impl ScheduleEvaluation {
    pub fn overlap_skip(
        &self,
        active: Option<&RoutineExecutionTrigger>,
    ) -> Option<RoutineSkipRecord> {
        let occurrence = self.latest_occurrence.as_ref()?;
        // A replayed checkpoint must not call the already accepted
        // scheduled occurrence (or its coalesced predecessors) a skip.
        if let Some(RoutineExecutionTrigger::Schedule { due_at, .. }) = active
            && occurrence.due_at <= due_at.parse::<DateTime<Utc>>().ok()?
        {
            return None;
        }
        Some(RoutineSkipRecord::new(
            occurrence.due_at,
            RoutineSkipReason::ActiveRunOverlap,
        ))
    }
}

/// Initialization and ordinary evaluation of the same saved schedule. It
/// deliberately makes no readiness, consent, claim, or skip decision.
pub enum SavedScheduleCheck {
    Baseline { next_at: DateTime<Utc> },
    Existing { evaluation: ScheduleEvaluation },
}

pub fn check_saved(
    cron: &str,
    time_basis: &RoutineTimeBasis,
    missed_runs: MissedRuns,
    fingerprint: &str,
    state: Option<&super::operational::RoutineScheduleState>,
    now: DateTime<Utc>,
) -> Result<SavedScheduleCheck, String> {
    let checkpoint = state
        .filter(|state| state.definition_fingerprint == fingerprint)
        .and_then(|state| DateTime::parse_from_rfc3339(&state.checkpoint_at).ok())
        .map(|value| value.with_timezone(&Utc));
    match checkpoint {
        Some(checkpoint) => Ok(SavedScheduleCheck::Existing {
            evaluation: evaluate(cron, time_basis, checkpoint, now, missed_runs)?,
        }),
        None => Ok(SavedScheduleCheck::Baseline {
            next_at: next_after(cron, time_basis, now)?,
        }),
    }
}

pub fn validate_cron(value: &str) -> Result<(), String> {
    if value.split_whitespace().count() != 5 {
        return Err("schedule cron must contain exactly five fields".into());
    }
    Cron::from_str(value)
        .map(|_| ())
        .map_err(|error| format!("invalid schedule cron: {error}"))
}

pub fn canonical_timezone(value: &str) -> Result<String, String> {
    Tz::from_str(value)
        .map(|timezone| timezone.name().to_string())
        .map_err(|_| format!("invalid IANA schedule timezone: {value}"))
}

pub fn validate_timezone(value: &str) -> Result<(), String> {
    canonical_timezone(value).map(|_| ())
}

pub fn effective_timezone(time_basis: &RoutineTimeBasis) -> Result<String, String> {
    match time_basis {
        RoutineTimeBasis::Local => iana_time_zone::get_timezone()
            .map_err(|error| format!("failed to resolve the current system IANA timezone: {error}"))
            .and_then(|timezone| canonical_timezone(&timezone)),
        RoutineTimeBasis::Fixed { timezone } => canonical_timezone(timezone),
    }
}

pub fn next_after(
    cron: &str,
    time_basis: &RoutineTimeBasis,
    after: DateTime<Utc>,
) -> Result<DateTime<Utc>, String> {
    let (cron, timezone) = parse(cron, time_basis)?;
    next_occurrence(&cron, timezone, after).map(|occurrence| occurrence.due_at)
}

pub fn evaluate(
    cron: &str,
    time_basis: &RoutineTimeBasis,
    checkpoint: DateTime<Utc>,
    now: DateTime<Utc>,
    missed_runs: MissedRuns,
) -> Result<ScheduleEvaluation, String> {
    let (cron, timezone) = parse(cron, time_basis)?;
    let mut cursor = checkpoint;
    let mut latest_due: Option<ScheduleOccurrence> = None;
    let mut previous_due: Option<ScheduleOccurrence> = None;

    loop {
        let occurrence = next_occurrence(&cron, timezone, cursor)?;
        if occurrence.due_at > now {
            let had_occurrence = latest_due.is_some();
            let due = match (latest_due.clone(), missed_runs) {
                (Some(due), MissedRuns::RunOnce) => Some(due),
                (Some(due), MissedRuns::Skip)
                    if now.signed_duration_since(due.due_at).num_seconds()
                        <= LIVE_SLOT_TOLERANCE_SECONDS =>
                {
                    Some(due)
                }
                _ => None,
            };
            let discarded = if due.is_some() {
                previous_due
            } else {
                latest_due.clone()
            };
            let latest_policy_skip = discarded.map(|discarded| {
                RoutineSkipRecord::new(
                    discarded.due_at,
                    match missed_runs {
                        MissedRuns::Skip => RoutineSkipReason::MissedSchedulePolicy,
                        MissedRuns::RunOnce => RoutineSkipReason::CoalescedSchedule,
                    },
                )
            });
            return Ok(ScheduleEvaluation {
                due,
                had_occurrence,
                next_at: occurrence.due_at,
                latest_policy_skip,
                latest_occurrence: latest_due,
            });
        }
        cursor = occurrence.due_at;
        previous_due = latest_due.replace(occurrence);
    }
}

fn parse(cron: &str, time_basis: &RoutineTimeBasis) -> Result<(Cron, Tz), String> {
    validate_cron(cron)?;
    let timezone = effective_timezone(time_basis)?;
    let cron = Cron::from_str(cron).map_err(|error| format!("invalid schedule cron: {error}"))?;
    let timezone = Tz::from_str(&timezone)
        .map_err(|_| format!("invalid IANA schedule timezone: {timezone}"))?;
    Ok((cron, timezone))
}

fn next_occurrence(
    cron: &Cron,
    timezone: Tz,
    after: DateTime<Utc>,
) -> Result<ScheduleOccurrence, String> {
    let mut nominal_cursor = DateTime::<Utc>::from_naive_utc_and_offset(
        after.with_timezone(&timezone).naive_local(),
        Utc,
    );
    loop {
        let nominal = cron
            .find_next_occurrence(&nominal_cursor, false)
            .map_err(|error| format!("failed to find cron occurrence: {error}"))?
            .naive_utc();
        let due_at = resolve_nominal(timezone, nominal)?;
        if due_at > after {
            return Ok(ScheduleOccurrence {
                due_at,
                nominal_civil_time: nominal.format(NOMINAL_FORMAT).to_string(),
            });
        }
        nominal_cursor = DateTime::<Utc>::from_naive_utc_and_offset(nominal, Utc);
    }
}

fn resolve_nominal(timezone: Tz, nominal: NaiveDateTime) -> Result<DateTime<Utc>, String> {
    match timezone.from_local_datetime(&nominal) {
        LocalResult::Single(value) => Ok(value.with_timezone(&Utc)),
        LocalResult::Ambiguous(first, second) => Ok(first.min(second).with_timezone(&Utc)),
        LocalResult::None => {
            for minutes in 1..=DST_GAP_SEARCH_MINUTES {
                let candidate = nominal + TimeDelta::minutes(minutes);
                match timezone.from_local_datetime(&candidate) {
                    LocalResult::Single(value) => return Ok(value.with_timezone(&Utc)),
                    LocalResult::Ambiguous(first, second) => {
                        return Ok(first.min(second).with_timezone(&Utc));
                    }
                    LocalResult::None => {}
                }
            }
            Err(format!(
                "failed to resolve nominal civil time {} in {}",
                nominal.format(NOMINAL_FORMAT),
                timezone.name()
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    fn utc(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(year, month, day, hour, minute, 0)
            .single()
            .expect("valid UTC fixture")
    }

    fn fixed(timezone: &str) -> RoutineTimeBasis {
        RoutineTimeBasis::Fixed {
            timezone: timezone.to_string(),
        }
    }

    #[test]
    fn saved_scheduler_baseline_and_evaluation_share_existing_calendar_rules() {
        use crate::routines::operational::RoutineScheduleState;
        let now = utc(2026, 8, 7, 12, 0);
        let state = RoutineScheduleState {
            definition_fingerprint: "same".into(),
            checkpoint_at: "2026-08-01T00:00:00Z".into(),
            next_run_at: "2026-08-01T09:00:00Z".into(),
        };
        let invalid = RoutineScheduleState {
            checkpoint_at: "broken".into(),
            ..state.clone()
        };
        for (fingerprint, expected) in [
            ("same", None),
            ("other", Some(&state)),
            ("same", Some(&invalid)),
        ] {
            assert!(matches!(
                check_saved("0 9 * * *", &fixed("UTC"), MissedRuns::RunOnce, fingerprint, expected, now).unwrap(),
                SavedScheduleCheck::Baseline { next_at } if next_at == utc(2026, 8, 8, 9, 0)
            ));
        }
        let SavedScheduleCheck::Existing { evaluation } = check_saved(
            "0 9 * * *",
            &fixed("UTC"),
            MissedRuns::RunOnce,
            "same",
            Some(&state),
            now,
        )
        .unwrap() else {
            panic!("existing expected schedule")
        };
        assert_eq!(evaluation.due.unwrap().due_at, utc(2026, 8, 7, 9, 0));
        let SavedScheduleCheck::Existing { evaluation } = check_saved(
            "0 9 * * *",
            &fixed("UTC"),
            MissedRuns::Skip,
            "same",
            Some(&state),
            now,
        )
        .unwrap() else {
            panic!("existing expected schedule")
        };
        assert!(evaluation.had_occurrence);
        assert!(evaluation.due.is_none());
    }

    #[test]
    fn five_field_cron_and_iana_timezone_are_strict() {
        assert!(validate_cron("0 9 * * 1-5").is_ok());
        assert!(validate_cron("0 0 9 * * 1-5").is_err());
        assert!(validate_timezone("Asia/Novosibirsk").is_ok());
        assert!(validate_timezone("Local").is_err());
        assert!(validate_cron("61 9 * * *").is_err());
    }

    #[test]
    fn skip_ignores_old_slots_but_runs_the_current_tick() {
        let basis = fixed("UTC");
        let missed = evaluate(
            "0 9 * * *",
            &basis,
            utc(2026, 8, 5, 8, 0),
            utc(2026, 8, 7, 12, 0),
            MissedRuns::Skip,
        )
        .expect("evaluate missed schedule");
        assert_eq!(missed.due, None);
        assert_eq!(missed.next_at, utc(2026, 8, 8, 9, 0));

        let live = evaluate(
            "0 9 * * *",
            &basis,
            utc(2026, 8, 7, 8, 59),
            utc(2026, 8, 7, 9, 1),
            MissedRuns::Skip,
        )
        .expect("evaluate live schedule");
        assert_eq!(live.due.map(|due| due.due_at), Some(utc(2026, 8, 7, 9, 0)));
    }

    #[test]
    fn confirmed_skip_identifies_nominal_discarded_slot_not_tick_or_accepted_occurrence() {
        let checkpoint = utc(2026, 8, 5, 8, 0);
        let now = utc(2026, 8, 7, 12, 0);
        let basis = fixed("UTC");
        for (policy, day, reason) in [
            (MissedRuns::Skip, 7, RoutineSkipReason::MissedSchedulePolicy),
            (MissedRuns::RunOnce, 6, RoutineSkipReason::CoalescedSchedule),
        ] {
            let evaluated = evaluate("0 9 * * *", &basis, checkpoint, now, policy).unwrap();
            assert_eq!(
                evaluated.latest_policy_skip,
                Some(RoutineSkipRecord::new(utc(2026, 8, day, 9, 0), reason))
            );
            assert_eq!(
                evaluated.overlap_skip(Some(&RoutineExecutionTrigger::Manual)),
                Some(RoutineSkipRecord::new(
                    utc(2026, 8, 7, 9, 0),
                    RoutineSkipReason::ActiveRunOverlap
                ))
            );
            let active = RoutineExecutionTrigger::Schedule {
                due_at: "2026-08-07T09:00:00Z".into(),
                nominal_civil_time: "2026-08-07T09:00".into(),
            };
            assert_eq!(evaluated.overlap_skip(Some(&active)), None);
        }
        let live_skip = evaluate(
            "0 9 * * *",
            &basis,
            checkpoint,
            utc(2026, 8, 7, 9, 1),
            MissedRuns::Skip,
        )
        .unwrap();
        assert!(live_skip.due.is_some());
        assert_eq!(
            live_skip.latest_policy_skip.unwrap().nominal_at,
            "2026-08-06T09:00:00.000000000Z"
        );
    }

    #[test]
    fn run_once_selects_only_the_latest_missed_slot() {
        let evaluation = evaluate(
            "0 9 * * *",
            &fixed("UTC"),
            utc(2026, 8, 1, 0, 0),
            utc(2026, 8, 7, 12, 0),
            MissedRuns::RunOnce,
        )
        .expect("evaluate run once");
        assert_eq!(
            evaluation.due.map(|due| due.due_at),
            Some(utc(2026, 8, 7, 9, 0))
        );
        assert_eq!(evaluation.next_at, utc(2026, 8, 8, 9, 0));
    }

    #[test]
    fn spring_forward_keeps_nominal_identity_and_runs_at_first_valid_minute() {
        let evaluation = evaluate(
            "30 2 * * *",
            &fixed("America/New_York"),
            utc(2026, 3, 8, 5, 0),
            utc(2026, 3, 8, 12, 0),
            MissedRuns::RunOnce,
        )
        .expect("evaluate spring DST");
        let due = evaluation.due.expect("spring occurrence");
        assert_eq!(due.due_at, utc(2026, 3, 8, 7, 0));
        assert_eq!(due.nominal_civil_time, "2026-03-08T02:30");
        assert_eq!(evaluation.next_at, utc(2026, 3, 9, 6, 30));
    }

    #[test]
    fn fall_back_has_one_logical_occurrence_for_the_overlapping_minute() {
        let evaluation = evaluate(
            "30 1 * * *",
            &fixed("America/New_York"),
            utc(2026, 11, 1, 4, 0),
            utc(2026, 11, 1, 7, 0),
            MissedRuns::RunOnce,
        )
        .expect("fall occurrence");
        let due = evaluation.due.expect("single due occurrence");
        assert_eq!(due.due_at, utc(2026, 11, 1, 5, 30));
        assert_eq!(due.nominal_civil_time, "2026-11-01T01:30");
        assert_eq!(evaluation.next_at, utc(2026, 11, 2, 6, 30));
    }

    #[test]
    fn a_timezone_change_recomputes_the_instant_without_changing_local_source_identity() {
        let cron = Cron::from_str("0 9 * * *").expect("cron");
        let after = utc(2026, 8, 26, 0, 0);
        let novosibirsk = next_occurrence(
            &cron,
            Tz::from_str("Asia/Novosibirsk").expect("timezone"),
            after,
        )
        .expect("Novosibirsk occurrence");
        let berlin = next_occurrence(
            &cron,
            Tz::from_str("Europe/Berlin").expect("timezone"),
            after,
        )
        .expect("Berlin occurrence");

        assert_eq!(novosibirsk.nominal_civil_time, "2026-08-26T09:00");
        assert_eq!(berlin.nominal_civil_time, "2026-08-26T09:00");
        assert_ne!(novosibirsk.due_at, berlin.due_at);
        assert_eq!(RoutineTimeBasis::Local.identity(), "local");
    }
}
