//! Schedules: start a workflow on a cron expression or at a fixed interval.
//!
//! ```no_run
//! use jackdaw::api::{CatchUp, Overlap, Schedule};
//! use jackdaw::prelude::*;
//!
//! #[workflow(namespace = "ops", name = "report", version = "1.0.0")]
//! struct Report;
//!
//! #[workflow_methods]
//! impl Report {
//!     #[run]
//!     async fn run(_ctx: &mut WorkflowContext<Self>, _: ()) -> WorkflowResult<()> {
//!         Ok(())
//!     }
//! }
//!
//! # fn main() -> Result<(), Error> {
//! let engine = Engine::builder()
//!     .workflow::<Report>()
//!     .schedule(Schedule::cron("nightly-report", "0 2 * * *", Report::run, ())?.catch_up(CatchUp::One))
//!     .build()?;
//! # let _ = engine;
//! # Ok(())
//! # }
//! ```
//!
//! Each fire starts an instance with the id `<schedule>/<fire time>` (for example
//! `nightly-report/2026-01-01T02:00:00Z`), so engines that share a store never start the same tick twice. When a fire
//! time was reached is stored, so a restart neither repeats a tick nor forgets one: ticks that passed while no engine
//! ran are handled by the schedule's [`CatchUp`] policy.
use super::engine::{Engine, ExecuteOptions};
use super::error::Error;
use super::task::BoxFuture;
use super::workflow::Runnable;
use chrono::{DateTime, Datelike, Duration as ChronoDuration, SecondsFormat, Timelike, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use tracing::Instrument;

// ---------------------------------------------------------------------------------------------------------------
// Cron expressions
// ---------------------------------------------------------------------------------------------------------------

/// A five-field cron expression: minute, hour, day of month, month, day of week (UTC).
///
/// Each field takes `*`, numbers, ranges (`1-5`), steps (`*/15`, `0-30/10`) and lists (`1,15`). Day of week is 0-7
/// with both 0 and 7 meaning Sunday. As in classic cron, when both day fields are restricted a day matches either.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cron {
    minutes: Allowed,
    hours: Allowed,
    months: Allowed,
    days: Days,
}

/// The values a cron field allows: a bit for each of 0 to 63, which covers every field. A value is only ever added
/// after the field's range has been checked, and anything outside the set is simply not in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Allowed(u64);

impl Allowed {
    const NONE: Self = Self(0);

    fn bit(value: u32) -> Option<u64> {
        1u64.checked_shl(value)
    }

    fn insert(&mut self, value: u32) {
        if let Some(bit) = Self::bit(value) {
            self.0 |= bit;
        }
    }

    fn contains(self, value: u32) -> bool {
        Self::bit(value).is_some_and(|bit| self.0 & bit != 0)
    }
}

/// Which days a cron expression runs on. As in classic cron, when both the day of the month and the day of the week
/// are restricted, a day that matches either counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Days {
    Every,
    OfMonth(Allowed),
    OfWeek(Allowed),
    Either { of_month: Allowed, of_week: Allowed },
}

fn parse_field(field: &str, min: u32, max: u32, what: &str) -> Result<(Allowed, bool), Error> {
    let mut allowed = Allowed::NONE;
    let invalid = || Error::invalid(format!("invalid cron {what} field `{field}`"));
    for part in field.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((range, step)) => (range, step.parse::<u32>().map_err(|_| invalid())?),
            None => (part, 1),
        };
        if step == 0 {
            return Err(invalid());
        }
        let (start, end) = if range == "*" {
            (min, max)
        } else if let Some((a, b)) = range.split_once('-') {
            (
                a.parse().map_err(|_| invalid())?,
                b.parse().map_err(|_| invalid())?,
            )
        } else {
            let value: u32 = range.parse().map_err(|_| invalid())?;
            (value, if part.contains('/') { max } else { value })
        };
        if start < min || end > max || start > end {
            return Err(invalid());
        }
        let mut value = start;
        while value <= end {
            allowed.insert(value);
            let Some(next) = value.checked_add(step) else {
                break;
            };
            value = next;
        }
    }
    Ok((allowed, field != "*"))
}

/// The most days month `month` (1 to 12) can have, counting February's leap day.
fn days_in(month: u32) -> u32 {
    match month {
        2 => 29,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

impl Cron {
    /// Parses `expression`.
    ///
    /// # Errors
    /// `Error::Invalid` naming the field that does not parse, or the day that no allowed month has.
    pub fn parse(expression: &str) -> Result<Self, Error> {
        let fields: Vec<&str> = expression.split_whitespace().collect();
        let [minute, hour, day, month, weekday] = fields.as_slice() else {
            return Err(Error::invalid(format!(
                "a cron expression has five fields (minute hour day month weekday), not `{expression}`"
            )));
        };
        let (minutes, _) = parse_field(minute, 0, 59, "minute")?;
        let (hours, _) = parse_field(hour, 0, 23, "hour")?;
        let (of_month, month_restricted) = parse_field(day, 1, 31, "day-of-month")?;
        let (months, _) = parse_field(month, 1, 12, "month")?;
        let (mut of_week, week_restricted) = parse_field(weekday, 0, 7, "day-of-week")?;
        if of_week.contains(7) {
            of_week.insert(0);
        }
        let days = match (month_restricted, week_restricted) {
            (true, true) => Days::Either { of_month, of_week },
            (true, false) => Days::OfMonth(of_month),
            (false, true) => Days::OfWeek(of_week),
            (false, false) => Days::Every,
        };
        // A day that no allowed month has never comes, and a schedule that never fires is a mistake.
        if let Days::OfMonth(of_month) = days
            && !(1..=12)
                .any(|m| months.contains(m) && (1..=days_in(m)).any(|d| of_month.contains(d)))
        {
            return Err(Error::invalid(format!(
                "invalid cron expression `{expression}`: no month of `{month}` has a day of `{day}`"
            )));
        }
        Ok(Self {
            minutes,
            hours,
            months,
            days,
        })
    }

    fn day_matches(&self, at: DateTime<Utc>) -> bool {
        let day = |set: Allowed| set.contains(at.day());
        let weekday = |set: Allowed| set.contains(at.weekday().num_days_from_sunday());
        let day_ok = match self.days {
            Days::Every => true,
            Days::OfMonth(of_month) => day(of_month),
            Days::OfWeek(of_week) => weekday(of_week),
            Days::Either { of_month, of_week } => day(of_month) || weekday(of_week),
        };
        self.months.contains(at.month()) && day_ok
    }

    /// The first time strictly after `after` that matches.
    #[must_use]
    pub fn next_after(&self, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let mut at = after
            .with_second(0)?
            .with_nanosecond(0)?
            .checked_add_signed(ChronoDuration::minutes(1))?;
        let limit = after.checked_add_signed(ChronoDuration::try_days(366 * 5)?)?;
        while at <= limit {
            if !self.day_matches(at) {
                at = at
                    .checked_add_signed(ChronoDuration::days(1))?
                    .with_hour(0)?
                    .with_minute(0)?;
                continue;
            }
            if !self.hours.contains(at.hour()) {
                at = at
                    .checked_add_signed(ChronoDuration::hours(1))?
                    .with_minute(0)?;
                continue;
            }
            if !self.minutes.contains(at.minute()) {
                at = at.checked_add_signed(ChronoDuration::minutes(1))?;
                continue;
            }
            return Some(at);
        }
        None
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Schedules
// ---------------------------------------------------------------------------------------------------------------

/// What to do with fire times that passed while no engine was running the schedule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub enum CatchUp {
    /// Fire none of them; continue with the next one. The default.
    #[default]
    Skip,
    /// Fire the latest one.
    One,
    /// Fire each of them, oldest first.
    All,
}

/// What to do when a fire time comes while the previous instance of the schedule is still running.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub enum Overlap {
    /// Start the new instance anyway. The default.
    #[default]
    Allow,
    /// Skip this fire time.
    Skip,
}

#[derive(Debug, Clone)]
enum When {
    Cron(Cron),
    Every(Duration),
}

impl When {
    fn next_after(&self, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
        match self {
            Self::Cron(cron) => cron.next_after(after),
            Self::Every(interval) => Some(super::clock::after(after, *interval)),
        }
    }
}

type Start = Arc<dyn Fn(Engine, String) -> BoxFuture<'static, Result<(), Error>> + Send + Sync>;

/// A workflow to start on a schedule. Register it with [`EngineBuilder::schedule`](super::EngineBuilder::schedule).
#[derive(Clone)]
pub struct Schedule {
    pub(crate) name: String,
    when: When,
    start: Start,
    catch_up: CatchUp,
    overlap: Overlap,
}

impl std::fmt::Debug for Schedule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Schedule")
            .field("name", &self.name)
            .field("when", &self.when)
            .field("catch_up", &self.catch_up)
            .field("overlap", &self.overlap)
            .finish_non_exhaustive()
    }
}

impl Schedule {
    /// Starts `workflow` with `input` at every time `cron` matches (UTC).
    ///
    /// # Errors
    /// `Error::Invalid` if the cron expression does not parse.
    pub fn cron<R>(
        name: impl Into<String>,
        cron: &str,
        workflow: R,
        input: R::In,
    ) -> Result<Self, Error>
    where
        R: Runnable + Clone + Send + Sync + 'static,
        R::In: Clone + Sync,
    {
        Ok(Self::new(
            name,
            When::Cron(Cron::parse(cron)?),
            workflow,
            input,
        ))
    }

    /// Starts `workflow` with `input` every `interval`, counted from when the schedule first runs.
    #[must_use]
    pub fn every<R>(name: impl Into<String>, interval: Duration, workflow: R, input: R::In) -> Self
    where
        R: Runnable + Clone + Send + Sync + 'static,
        R::In: Clone + Sync,
    {
        Self::new(name, When::Every(interval), workflow, input)
    }

    fn new<R>(name: impl Into<String>, when: When, workflow: R, input: R::In) -> Self
    where
        R: Runnable + Clone + Send + Sync + 'static,
        R::In: Clone + Sync,
    {
        let start: Start = Arc::new(move |engine: Engine, id: String| {
            let (workflow, input) = (workflow.clone(), input.clone());
            Box::pin(async move {
                engine
                    .execute_with(workflow, input, ExecuteOptions::new().id(id).create_only())
                    .await
                    .map(|_| ())
            })
        });
        Self {
            name: name.into(),
            when,
            start,
            catch_up: CatchUp::Skip,
            overlap: Overlap::Allow,
        }
    }

    /// The schedule a YAML workflow declares in its `schedule` block: `cron` or `every`. The schedule is named after
    /// the workflow (`namespace/name/version`), so its instances are `namespace/name/version/<fire time>`.
    ///
    /// ```
    /// use jackdaw::api::Schedule;
    /// use jackdaw::prelude::*;
    ///
    /// let workflow = Workflow::<serde_json::Value, serde_json::Value>::from_yaml(
    ///     r#"
    /// document: { dsl: '1.0.0', namespace: ops, name: nightly, version: '1.0.0' }
    /// schedule: { cron: '0 2 * * *' }
    /// do:
    ///   - report:
    ///       set:
    ///         done: true
    /// "#,
    /// )?;
    /// let engine = Engine::builder()
    ///     .schedule(Schedule::from_workflow(workflow, serde_json::json!({}))?)
    ///     .build()?;
    /// # let _ = engine;
    /// # Ok::<(), Error>(())
    /// ```
    ///
    /// # Errors
    /// `Error::Invalid` if the workflow has no schedule, its cron expression does not parse, or it uses `after` or
    /// `on`, which the engine does not schedule.
    #[cfg(feature = "yaml")]
    #[cfg_attr(docsrs, doc(cfg(feature = "yaml")))]
    pub fn from_workflow<I, O>(
        workflow: super::workflow::Workflow<I, O>,
        input: I,
    ) -> Result<Self, Error>
    where
        I: Serialize + Clone + Send + Sync + 'static,
        O: serde::de::DeserializeOwned + Send + 'static,
    {
        let definition = workflow.definition();
        let name = crate::durableengine::workflow_key(definition);
        let Some(schedule) = &definition.schedule else {
            return Err(Error::invalid(format!(
                "YAML workflow {name} has no `schedule`"
            )));
        };
        if schedule.after.is_some() || schedule.on.is_some() {
            return Err(Error::invalid(format!(
                "YAML workflow {name} is scheduled with `after` or `on`; the engine schedules `cron` and `every`"
            )));
        }
        let when = match (&schedule.cron, &schedule.every) {
            (Some(cron), None) => When::Cron(Cron::parse(cron)?),
            (None, Some(every)) => When::Every(Duration::from_millis(every.total_milliseconds())),
            (Some(_), Some(_)) => {
                return Err(Error::invalid(format!(
                    "YAML workflow {name} sets both `cron` and `every` in its schedule"
                )));
            }
            (None, None) => {
                return Err(Error::invalid(format!(
                    "YAML workflow {name} has a `schedule` with neither `cron` nor `every`"
                )));
            }
        };
        Ok(Self::new(name, when, workflow, input))
    }

    /// What to do with fire times that passed while no engine ran.
    #[must_use]
    pub fn catch_up(mut self, policy: CatchUp) -> Self {
        self.catch_up = policy;
        self
    }

    /// What to do when the previous instance is still running.
    #[must_use]
    pub fn overlap(mut self, policy: Overlap) -> Self {
        self.overlap = policy;
        self
    }

    /// The instance id of the fire at `at`.
    #[must_use]
    pub fn instance_id(&self, at: DateTime<Utc>) -> String {
        format!(
            "{}/{}",
            self.name,
            at.to_rfc3339_opts(SecondsFormat::Secs, true)
        )
    }
}

/// The durable part of a schedule.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct ScheduleState {
    /// The last fire time that was handled (fired or skipped).
    pub last: Option<DateTime<Utc>>,
    pub paused: bool,
    pub removed: bool,
    /// The instance started by the latest fire.
    pub latest: Option<String>,
}

pub(crate) fn state_id(name: &str) -> String {
    format!("__jackdaw_schedule__/{name}")
}

async fn load_state(engine: &Engine, name: &str) -> Result<ScheduleState, Error> {
    let checkpoint = engine
        .shared()
        .persistence
        .get_checkpoint(&state_id(name))
        .await?;
    Ok(checkpoint
        .and_then(|checkpoint| {
            serde_json::from_value(checkpoint.data.get("schedule")?.clone()).ok()
        })
        .unwrap_or_default())
}

pub(crate) async fn save_state(
    engine: &Engine,
    name: &str,
    state: &ScheduleState,
) -> Result<(), Error> {
    engine
        .shared()
        .persistence
        .save_checkpoint(crate::workflow::WorkflowCheckpoint {
            instance_id: state_id(name),
            current_task: String::new(),
            data: json!({ "schedule": state }),
            timestamp: Utc::now(),
        })
        .await?;
    Ok(())
}

pub(crate) async fn update_state(
    engine: &Engine,
    name: &str,
    change: impl FnOnce(&mut ScheduleState),
) -> Result<(), Error> {
    let mut state = load_state(engine, name).await?;
    change(&mut state);
    save_state(engine, name, &state).await?;
    engine.shared().schedules_changed.notify_waiters();
    Ok(())
}

impl Schedule {
    /// Fires the tick due `at`, in a span of its own that the instance it starts runs under.
    async fn fire(
        &self,
        engine: &Engine,
        at: DateTime<Utc>,
        state: &mut ScheduleState,
    ) -> Result<(), Error> {
        let lag = engine
            .shared()
            .clock
            .now()
            .signed_duration_since(at)
            .to_std()
            .unwrap_or_default();
        let span = super::observe::schedule_span(&self.name, at, lag);
        let fired = self
            .fire_in_span(engine, at, state)
            .instrument(span.clone())
            .await;
        let result = match &fired {
            Ok(result) => *result,
            Err(error) => {
                super::observe::record_error(
                    &span,
                    super::observe::error_type(error),
                    &error.to_string(),
                );
                "error"
            }
        };
        span.record("schedule.result", result);
        super::observe::schedule_fired(&self.name, result, lag);
        fired.map(|_| ())
    }

    /// Returns what came of the tick: `started`, `already_started` or `skipped_overlap`.
    async fn fire_in_span(
        &self,
        engine: &Engine,
        at: DateTime<Utc>,
        state: &mut ScheduleState,
    ) -> Result<&'static str, Error> {
        let skip = self.overlap == Overlap::Skip
            && match &state.latest {
                Some(latest) => matches!(engine.status(latest).await, Ok(super::Status::Running)),
                None => false,
            };
        let mut result = "skipped_overlap";
        if !skip {
            let id = self.instance_id(at);
            tracing::Span::current().record("instance.id", id.as_str());
            match (self.start)(engine.clone(), id.clone()).await {
                // The instance exists: another engine on the same store (or this one, before a restart) fired this
                // tick. It is never attached to, since that would resume it next to the engine already running it.
                Ok(()) => {
                    result = "started";
                    state.latest = Some(id);
                }
                Err(Error::Invalid(_)) => {
                    result = "already_started";
                    state.latest = Some(id);
                }
                Err(error) => return Err(error),
            }
        }
        state.last = Some(at);
        save_state(engine, &self.name, state).await?;
        Ok(result)
    }

    /// Runs the schedule until it is removed or the engine is dropped.
    pub(crate) async fn run(
        self,
        shared: std::sync::Weak<super::runtime::Shared>,
    ) -> Result<(), Error> {
        let mut starting = true;
        loop {
            let engine = Engine::from_shared(
                shared
                    .upgrade()
                    .ok_or_else(|| Error::Engine("dropped".into()))?,
            );
            let clock = Arc::clone(&engine.shared().clock);
            let changed = Arc::clone(&engine.shared().schedules_changed);
            let notified = changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let mut state = load_state(&engine, &self.name).await?;
            if state.removed {
                return Ok(());
            }
            if state.paused {
                drop(engine);
                notified.await;
                starting = true;
                continue;
            }
            let now = clock.now();
            let Some(last) = state.last else {
                // First run: fire times count from now.
                state.last = Some(now);
                save_state(&engine, &self.name, &state).await?;
                continue;
            };
            if starting {
                starting = false;
                // Fire times that passed while no engine ran this schedule.
                let mut missed = Vec::new();
                let mut at = last;
                while let Some(next) = self.when.next_after(at) {
                    if next > now || missed.len() >= 10_000 {
                        break;
                    }
                    missed.push(next);
                    at = next;
                }
                if let Some(&latest) = missed.last() {
                    match self.catch_up {
                        CatchUp::Skip => {
                            state.last = Some(latest);
                            save_state(&engine, &self.name, &state).await?;
                        }
                        CatchUp::One => self.fire(&engine, latest, &mut state).await?,
                        CatchUp::All => {
                            for at in missed {
                                self.fire(&engine, at, &mut state).await?;
                            }
                        }
                    }
                    continue;
                }
            }
            let Some(next) = self.when.next_after(last) else {
                return Ok(());
            };
            if next <= now {
                self.fire(&engine, next, &mut state).await?;
                continue;
            }
            drop(engine);
            tokio::select! {
                () = clock.sleep_until(next) => {}
                () = &mut notified => {}
            }
        }
    }
}

/// Runs a schedule and logs (instead of losing silently) why it stopped.
pub(crate) async fn drive(schedule: Schedule, shared: std::sync::Weak<super::runtime::Shared>) {
    let name = schedule.name.clone();
    if let Err(error) = schedule.run(shared).await {
        tracing::error!(schedule = %name, %error, "a schedule stopped");
    }
}

#[cfg(test)]
mod step_tests {
    use super::parse_field;

    #[test]
    fn a_step_longer_than_the_range_allows_only_its_start() {
        let (allowed, _) = parse_field("2-5/4294967295", 0, 59, "minute").unwrap();
        let minutes: Vec<u32> = (0..60).filter(|&m| allowed.contains(m)).collect();
        assert_eq!(minutes, [2]);
    }
}
