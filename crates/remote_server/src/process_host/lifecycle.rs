//! When the process host ends a terminal: closed by its client, detached for too long, left
//! behind by a client that said goodbye, or exited long ago.

use std::time::{Duration, Instant};

/// Between the hangup of a terminal and its kill, for programs that ignore the hangup.
pub(super) const KILL_DELAY: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug)]
pub(super) struct Lifetimes {
    /// How long a terminal runs without an attachment, as after a network failure or while its
    /// client is closed.
    pub detached: Duration,
    /// How long a terminal that its client will not look for again runs without an attachment,
    /// once the client said goodbye.
    pub goodbye: Duration,
    /// How long the final screen and exit status of a terminal can still be attached to.
    pub exited: Duration,
}

impl Lifetimes {
    /// How often the terminals are checked, so that none outlives its lifetime by much.
    pub fn check_interval(&self) -> Duration {
        (self.detached.min(self.goodbye).min(self.exited) / 4)
            .clamp(Duration::from_millis(100), Duration::from_secs(10))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Reaping {
    Keep,
    HangUp,
    Kill,
    Free,
}

#[derive(Clone, Debug)]
pub(super) struct Lifecycle {
    pub detached_since: Option<Instant>,
    /// When the client said goodbye, unless it attached again since.
    pub goodbye_at: Option<Instant>,
    pub hangup_sent_at: Option<Instant>,
    pub kill_sent: bool,
    pub exited_at: Option<Instant>,
    /// Closed by its client, which no longer wants its screen.
    pub closed: bool,
    /// Its client looks for it again after a restart.
    pub persistent: bool,
}

impl Lifecycle {
    pub fn new(now: Instant) -> Self {
        Self {
            detached_since: Some(now),
            goodbye_at: None,
            hangup_sent_at: None,
            kill_sent: false,
            exited_at: None,
            closed: false,
            persistent: false,
        }
    }

    pub fn attach(&mut self) {
        self.detached_since = None;
        self.goodbye_at = None;
        // A terminal hung up for its detachment is spared, but not one its client closed.
        if !self.closed {
            self.hangup_sent_at = None;
            self.kill_sent = false;
        }
    }

    pub fn detach(&mut self, now: Instant) {
        self.detached_since = Some(now);
    }

    pub fn say_goodbye(&mut self, now: Instant) {
        self.goodbye_at = Some(now);
    }

    pub fn close(&mut self, now: Instant) {
        self.closed = true;
        self.hangup_sent_at.get_or_insert(now);
    }

    /// What to do with the terminal at `now`. The caller records the signals it sends.
    pub fn reaping(&self, now: Instant, lifetimes: &Lifetimes) -> Reaping {
        if let Some(exited_at) = self.exited_at {
            let retention = if self.closed {
                Duration::ZERO
            } else {
                lifetimes.exited
            };
            return if now.saturating_duration_since(exited_at) >= retention {
                Reaping::Free
            } else {
                Reaping::Keep
            };
        }
        if let Some(hangup_sent_at) = self.hangup_sent_at {
            return if !self.kill_sent && now.saturating_duration_since(hangup_sent_at) >= KILL_DELAY
            {
                Reaping::Kill
            } else {
                Reaping::Keep
            };
        }
        let Some(detached_since) = self.detached_since else {
            return Reaping::Keep;
        };
        let mut deadline = detached_since + lifetimes.detached;
        if let Some(goodbye_at) = self.goodbye_at
            && !self.persistent
        {
            deadline = deadline.min(detached_since.max(goodbye_at) + lifetimes.goodbye);
        }
        if now >= deadline {
            Reaping::HangUp
        } else {
            Reaping::Keep
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIFETIMES: Lifetimes = Lifetimes {
        detached: Duration::from_secs(3 * 60 * 60),
        goodbye: Duration::from_secs(5 * 60),
        exited: Duration::from_secs(5 * 60),
    };

    fn minutes(minutes: u64) -> Duration {
        Duration::from_secs(minutes * 60)
    }

    #[test]
    fn detached_terminals_are_hung_up_then_killed() {
        let start = Instant::now();
        let mut lifecycle = Lifecycle::new(start);
        lifecycle.attach();
        assert_eq!(
            lifecycle.reaping(start + minutes(600), &LIFETIMES),
            Reaping::Keep,
            "an attached terminal runs as long as it wants"
        );

        lifecycle.detach(start);
        assert_eq!(
            lifecycle.reaping(start + minutes(179), &LIFETIMES),
            Reaping::Keep
        );
        let hangup = start + minutes(180);
        assert_eq!(lifecycle.reaping(hangup, &LIFETIMES), Reaping::HangUp);
        lifecycle.hangup_sent_at = Some(hangup);
        assert_eq!(lifecycle.reaping(hangup, &LIFETIMES), Reaping::Keep);
        assert_eq!(
            lifecycle.reaping(hangup + KILL_DELAY, &LIFETIMES),
            Reaping::Kill
        );
        lifecycle.kill_sent = true;
        assert_eq!(
            lifecycle.reaping(hangup + KILL_DELAY, &LIFETIMES),
            Reaping::Keep,
            "killed once"
        );

        // Attached again before the kill: spared.
        lifecycle.attach();
        assert_eq!(
            lifecycle.reaping(hangup + KILL_DELAY * 2, &LIFETIMES),
            Reaping::Keep
        );
    }

    #[test]
    fn terminals_left_behind_end_sooner_unless_persistent() {
        let start = Instant::now();
        let mut left = Lifecycle::new(start);
        left.say_goodbye(start + minutes(10));
        assert_eq!(left.reaping(start + minutes(14), &LIFETIMES), Reaping::Keep);
        assert_eq!(
            left.reaping(start + minutes(15), &LIFETIMES),
            Reaping::HangUp,
            "five minutes after the goodbye"
        );

        let mut persistent = Lifecycle::new(start);
        persistent.persistent = true;
        persistent.say_goodbye(start);
        assert_eq!(
            persistent.reaping(start + minutes(179), &LIFETIMES),
            Reaping::Keep,
            "its client will look for it again"
        );
        assert_eq!(
            persistent.reaping(start + minutes(180), &LIFETIMES),
            Reaping::HangUp
        );

        // A goodbye never extends the time a terminal has left.
        let mut late = Lifecycle::new(start);
        late.say_goodbye(start + minutes(178));
        assert_eq!(
            late.reaping(start + minutes(180), &LIFETIMES),
            Reaping::HangUp
        );

        // Attaching again cancels the goodbye.
        let mut back = Lifecycle::new(start);
        back.say_goodbye(start);
        back.attach();
        back.detach(start + minutes(1));
        assert_eq!(back.reaping(start + minutes(60), &LIFETIMES), Reaping::Keep);
    }

    #[test]
    fn closed_terminals_are_killed_and_freed_at_once() {
        let start = Instant::now();
        let mut lifecycle = Lifecycle::new(start);
        lifecycle.attach();
        lifecycle.close(start);
        assert_eq!(lifecycle.reaping(start, &LIFETIMES), Reaping::Keep);
        assert_eq!(
            lifecycle.reaping(start + KILL_DELAY, &LIFETIMES),
            Reaping::Kill
        );
        lifecycle.attach();
        assert_eq!(
            lifecycle.reaping(start + KILL_DELAY, &LIFETIMES),
            Reaping::Kill,
            "attaching does not spare a closed terminal"
        );

        lifecycle.exited_at = Some(start + Duration::from_secs(1));
        assert_eq!(
            lifecycle.reaping(start + Duration::from_secs(1), &LIFETIMES),
            Reaping::Free,
            "nobody looks at the screen of a closed terminal"
        );
    }

    #[test]
    fn exited_terminals_stay_a_while() {
        let start = Instant::now();
        let mut lifecycle = Lifecycle::new(start);
        lifecycle.exited_at = Some(start);
        assert_eq!(
            lifecycle.reaping(start + minutes(4), &LIFETIMES),
            Reaping::Keep
        );
        assert_eq!(
            lifecycle.reaping(start + minutes(5), &LIFETIMES),
            Reaping::Free
        );
    }
}
