use std::time::Duration;
use tokio::time::{interval_at, Instant, Interval, MissedTickBehavior};

#[derive(Debug, Clone, Copy)]
pub enum SchedulerEvent {
    SwitchImage,
    RefreshRemote,
}

fn make_interval(period: Duration) -> Interval {
    let mut interval = interval_at(Instant::now() + period, period);
    interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    interval
}

pub struct Scheduler {
    switch_interval: Interval,
    remote_interval: Interval,
}

impl Scheduler {
    /// `switch_every` is the *base* tick: the shortest interval any display or
    /// collection asked for. The main loop checks per-display deadlines on
    /// every tick, so a fast display still switches on time while the others
    /// keep their own (or the global) interval.
    pub fn new(switch_every: Duration, remote_every: Duration) -> Self {
        Self {
            switch_interval: make_interval(switch_every),
            remote_interval: make_interval(remote_every),
        }
    }

    /// Re-arm both timers after the intervals changed at runtime.
    pub fn replace(&mut self, switch_every: Duration, remote_every: Duration) {
        self.switch_interval = make_interval(switch_every);
        self.remote_interval = make_interval(remote_every);
    }

    pub async fn next_event(&mut self) -> SchedulerEvent {
        tokio::select! {
            _ = self.switch_interval.tick() => SchedulerEvent::SwitchImage,
            _ = self.remote_interval.tick() => SchedulerEvent::RefreshRemote,
        }
    }
}
