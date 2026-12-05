//! The daemon is the only owner of these clocks. Never replay a missed interval or
//! launch from an uncommitted cursor. Launches use the normal session manager.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use croner::Cron;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, watch};
use tokio::task::JoinSet;

use super::{Server, Trigger, Writer};
use crate::schedule::Schedule;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) struct Cursor {
    schedule: Arc<Schedule>,
    next_at: DateTime<Utc>,
}

impl Cursor {
    pub(super) fn validate(&self, name: &str) -> Result<()> {
        ensure!(
            self.schedule.name == name && self.schedule.repo.is_absolute(),
            "invalid saved schedule identity or repo for {name:?}"
        );
        let clock = self.schedule.validate()?;
        ensure!(
            self.next_at.timestamp_subsec_nanos() == 0 && clock.is_time_matching(&self.next_at)?,
            "invalid saved schedule slot for {name:?}"
        );
        Ok(())
    }
}

struct Clock {
    pattern: Cron,
    next_at: DateTime<Utc>,
}

impl Clock {
    /// A changed recipe has no history. Return the first missed slot separately
    /// so even years of downtime cost one calendar search, not one task per slot.
    fn resume(
        schedule: &Schedule,
        saved: Option<&Cursor>,
        now: DateTime<Utc>,
    ) -> Result<(Self, Option<DateTime<Utc>>)> {
        let pattern = schedule.validate()?;
        let saved = saved
            .filter(|cursor| cursor.schedule.as_ref() == schedule)
            .map(|cursor| cursor.next_at);
        let missed = saved.filter(|&next| next <= now);
        let next_at = match saved {
            Some(next) if next > now => next, // Includes a clock that went backwards.
            _ => pattern
                .find_next_occurrence(&now, false)
                .context("cron has no future slot")?,
        };
        Ok((Self { pattern, next_at }, missed))
    }

    /// Late wakes (sleep, a slow checkout, clock adjustment) run at most the
    /// latest due slot and skip intermediate ones. The caller reports the gap.
    fn due(&mut self, now: DateTime<Utc>) -> Result<DateTime<Utc>> {
        let slot = self.next_at;
        self.next_at = self.pattern.find_next_occurrence(&slot, false)?;
        if self.next_at > now {
            Ok(slot)
        } else {
            self.next_at = self.pattern.find_next_occurrence(&now, false)?;
            Ok(self.pattern.find_previous_occurrence(&now, true)?)
        }
    }
}

pub(super) struct Scheduler {
    stop: watch::Sender<()>,
    workers: JoinSet<()>,
}

fn utc_now() -> DateTime<Utc> {
    SystemTime::now().into()
}

impl Scheduler {
    pub(super) async fn start(server: Arc<Server>, writer: Arc<Mutex<Writer>>) -> Result<Self> {
        let now = utc_now();
        let mut clocks = Vec::with_capacity(server.schedules.len());
        let mut cursors = BTreeMap::new();
        let mut registry = server.registry.lock().await;
        for schedule in server.schedules.iter() {
            let (clock, missed) =
                Clock::resume(schedule, registry.schedule_cursors.get(&schedule.name), now)
                    .with_context(|| format!("initialize schedule {:?}", schedule.name))?;
            if let Some(first) = missed {
                eprintln!(
                    "schedule {}: missed slot(s) in [{first}, {now}] during downtime; skipped, next {}",
                    schedule.name, clock.next_at
                );
            }
            cursors.insert(
                schedule.name.clone(),
                Cursor {
                    schedule: Arc::new(schedule.clone()),
                    next_at: clock.next_at,
                },
            );
            clocks.push(clock);
        }
        let changed = registry.schedule_cursors != cursors;
        if changed {
            registry.schedule_cursors = cursors;
            registry.topology += 1;
        }
        drop(registry);
        if changed {
            Writer::checkpoint(&writer, &server, Trigger::Mutation)
                .await
                .context("checkpoint schedule cursors")?;
        }
        let (stop, _) = watch::channel(());
        let mut workers = JoinSet::new();
        for (index, clock) in clocks.into_iter().enumerate() {
            let server = Arc::clone(&server);
            let writer = Arc::clone(&writer);
            let stop = stop.subscribe();
            workers.spawn(async move {
                let schedule = &server.schedules[index];
                if let Err(e) = run(&server, &writer, schedule, clock, stop).await {
                    eprintln!("schedule {} stopped: {e:#}", schedule.name);
                }
            });
        }
        Ok(Self { stop, workers })
    }

    pub(super) async fn stop(mut self) -> Result<()> {
        self.stop.send_replace(());
        // Finish (don't cancel) any in-flight Git checkout, PTY install or save.
        let mut joined = Ok(());
        while let Some(result) = self.workers.join_next().await {
            joined = joined.and(result.context("scheduler worker stopped"));
        }
        joined
    }
}

async fn run(
    server: &Arc<Server>,
    writer: &Arc<Mutex<Writer>>,
    schedule: &Schedule,
    mut clock: Clock,
    mut stop: watch::Receiver<()>,
) -> Result<()> {
    loop {
        if stop.has_changed().unwrap_or(true) {
            return Ok(());
        }
        let now = utc_now();
        if clock.next_at > now {
            // Tokio sleeps on monotonic time. Re-sample UTC after a bounded wait
            // to notice wall-clock adjustments even for an annual schedule.
            let delay = (clock.next_at - now).to_std()?.min(Duration::from_secs(30));
            tokio::select! {
                biased;
                _ = stop.changed() => return Ok(()),
                _ = tokio::time::sleep(delay) => continue,
            }
        }
        let first = clock.next_at;
        let slot = clock.due(now)?;
        if slot != first {
            eprintln!(
                "schedule {}: delayed, skipped slot(s) in [{first}, {slot}); running latest only",
                schedule.name
            );
        }
        {
            let mut registry = server.registry.lock().await;
            registry
                .schedule_cursors
                .get_mut(&schedule.name)
                .unwrap()
                .next_at = clock.next_at;
            registry.topology += 1;
        }
        if let Err(e) = Writer::checkpoint(writer, server, Trigger::Mutation).await {
            eprintln!(
                "schedule {} at {slot}: cursor checkpoint failed; not launching: {e:#}",
                schedule.name
            );
            continue;
        }
        let name = format!("{}-{}", schedule.name, slot.timestamp());
        match server.spawn_scheduled(name, schedule).await {
            Ok(info) => {
                eprintln!(
                    "schedule {} at {slot}: started session {} ({})",
                    schedule.name, info.id, info.name
                );
                if let Err(e) = Writer::checkpoint(writer, server, Trigger::Mutation).await {
                    eprintln!(
                        "schedule {} at {slot}: session checkpoint failed: {e:#}",
                        schedule.name
                    );
                }
            }
            Err(fault) => eprintln!(
                "schedule {} at {slot}: launch failed ({}): {:#}",
                schedule.name, fault.code, fault.cause
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(s: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(s, 0).unwrap()
    }

    #[test]
    fn restart_skips_old_slots_but_not_the_first_new_slot() -> Result<()> {
        let mut job = Schedule {
            version: 1,
            name: "hourly".into(),
            cron: "0 * * * *".into(),
            harness: "codex".into(),
            task: "review".into(),
            repo: "a".into(),
        };
        let cursor = Cursor {
            schedule: Arc::new(job.clone()),
            next_at: t(3_600),
        };
        let (mut clock, missed) = Clock::resume(&job, Some(&cursor), t(360_005))?;
        assert_eq!(missed, Some(t(3_600)));
        assert_eq!(clock.next_at, t(363_600));
        assert_eq!(clock.due(t(363_600))?, t(363_600));
        assert_eq!(clock.next_at, t(367_200));
        // Restoring before our recorded cursor must not pull it backwards.
        assert_eq!(
            Clock::resume(&job, Some(&cursor), t(-3_700))?.0.next_at,
            t(3_600)
        );
        job.task = "different work".into();
        for saved in [Some(&cursor), None] {
            let (clock, missed) = Clock::resume(&job, saved, t(360_005))?;
            assert_eq!((clock.next_at, missed), (t(363_600), None));
        }
        Ok(())
    }

    #[test]
    fn late_wake_coalesces_many_due_slots_into_one_actual_launch() -> Result<()> {
        let mut clock = Clock {
            pattern: "*/10 * * * * *".parse()?,
            next_at: t(10),
        };
        assert_eq!(clock.due(t(3_656))?, t(3_650));
        assert_eq!(clock.next_at, t(3_660));
        Ok(())
    }
}
