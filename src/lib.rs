#![forbid(unsafe_code)]
// SPDX-License-Identifier: GPL-3.0-or-later
//! SigmaOS-service-restart: systemd Restart= policy engine.
//!
//! Models systemd's restart decision: given a unit's Restart= mode,
//! the process result (exit status/signal), and rate-limit state,
//! decide whether to restart and after how long.
//!
//! Modes (systemd.service(5)):
//!   no, always, on-success, on-failure, on-abnormal, on-watchdog,
//!   on-abort, on-start-limit-hit.
//!
//! Rate limiting: StartLimitBurst restarts within StartLimitIntervalSec
//! (default 5/10s); exceeded → unit enters failed state.
//!
//! Also parses `Restart=`/`RestartSec=`/`StartLimit*` from unit files
//! and reads live values via `systemctl show`.
//!
//! Env: `SIGMAOS_SYSTEMCTL`.

use std::io;
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// systemd Restart= modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartMode {
    /// Never restart.
    No,
    /// Always.
    Always,
    /// Only clean exit (status 0, no signal).
    OnSuccess,
    /// Nonzero exit or signal.
    OnFailure,
    /// Signal other than clean/SIGTERM/SIGINT, or watchdog.
    OnAbnormal,
    /// Watchdog timeout.
    OnWatchdog,
    /// Explicit abort (SIGABRT) or clean exit.
    OnAbort,
    /// Only when start-limit hit.
    OnStartLimitHit,
    /// Unrecognized → treated as No.
    Unknown,
}

impl RestartMode {
    /// Parse a `Restart=` value.
    pub fn parse(s: &str) -> Self {
        match s.trim() {
            "no" => Self::No,
            "always" => Self::Always,
            "on-success" => Self::OnSuccess,
            "on-failure" => Self::OnFailure,
            "on-abnormal" => Self::OnAbnormal,
            "on-watchdog" => Self::OnWatchdog,
            "on-abort" => Self::OnAbort,
            "on-start-limit-hit" => Self::OnStartLimitHit,
            _ => Self::Unknown,
        }
    }
}

/// How the previous run ended — systemd's RESULT classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitKind {
    /// Exit code 0, no signal.
    Clean,
    /// Exit code != 0.
    ExitCode,
    /// Killed by signal.
    Signal,
    /// Watchdog killed it.
    Watchdog,
    /// Explicit abort.
    Abort,
    /// Timeout kill.
    Timeout,
}

/// Restart policy for a unit.
#[derive(Debug, Clone)]
pub struct RestartPolicy {
    /// Restart= mode.
    pub mode: RestartMode,
    /// RestartSec= delay.
    pub restart_sec: Duration,
    /// StartLimitBurst count (0 = unlimited).
    pub burst: u32,
    /// StartLimitIntervalSec window.
    pub interval: Duration,
}

impl Default for RestartPolicy {
    /// systemd defaults: Restart=no, RestartSec=100ms,
    /// StartLimitIntervalSec=10s, StartLimitBurst=5.
    fn default() -> Self {
        Self {
            mode: RestartMode::No,
            restart_sec: Duration::from_millis(100),
            burst: 5,
            interval: Duration::from_secs(10),
        }
    }
}

/// Parse systemd time span: `100ms`, `5s`, `1min`, `2h`, `1d`,
/// bare number = seconds.
pub fn parse_timespan(s: &str) -> Option<Duration> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    if let Ok(secs) = t.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    // split trailing unit suffix
    let split = t.find(|c: char| c.is_alphabetic()).unwrap_or(t.len());
    let (num, unit) = t.split_at(split);
    let n: u64 = num.parse().ok()?;
    let mult = match unit {
        "us" | "µs" => return Some(Duration::from_micros(n)),
        "ms" => 1_000_000, // ns per ms
        "s" | "sec" | "second" | "seconds" => 1_000_000_000,
        "min" | "minute" | "minutes" => 60 * 1_000_000_000,
        "h" | "hour" | "hours" => 3600 * 1_000_000_000,
        "d" | "day" | "days" => 86400 * 1_000_000_000,
        "w" | "week" | "weeks" => 604800 * 1_000_000_000,
        "M" | "month" | "months" => 2629800 * 1_000_000_000,
        "y" | "year" | "years" => 31557600 * 1_000_000_000,
        _ => return None,
    };
    Some(Duration::from_nanos(n.saturating_mul(mult)))
}

/// Rate-limit state: timestamps of recent starts.
#[derive(Debug, Clone, Default)]
pub struct RateLimit {
    /// Start times (secs since epoch) within window.
    pub starts: Vec<u64>,
}

impl RateLimit {
    /// Whether adding a new start exceeds burst within interval.
    pub fn exceeded(&self, burst: u32, interval: Duration, now: u64) -> bool {
        if burst == 0 {
            return false; // unlimited
        }
        let window = interval.as_secs();
        let recent = self
            .starts
            .iter()
            .filter(|&&t| now.saturating_sub(t) < window)
            .count();
        recent as u32 >= burst
    }
    /// Record a start.
    pub fn record(&mut self, now: u64) {
        self.starts.push(now);
        self.starts.retain(|&t| t <= now);
    }
    /// Prune old entries.
    pub fn prune(&mut self, interval: Duration, now: u64) {
        let window = interval.as_secs();
        self.starts.retain(|&t| now.saturating_sub(t) < window);
    }
}

/// Restart decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Restart after delay.
    Restart { delay: Duration },
    /// Give up (rate limit or mode says no).
    GiveUp { reason: String },
}

/// Core decision: should this unit restart after `kind`?
///
/// `start_limit_hit` indicates systemd already tripped the rate limit
/// (separate from our RateLimit bookkeeping).
pub fn decide(
    policy: &RestartPolicy,
    kind: ExitKind,
    rate: &RateLimit,
    start_limit_hit: bool,
) -> Decision {
    if start_limit_hit {
        return match policy.mode {
            RestartMode::OnStartLimitHit => Decision::Restart {
                delay: policy.restart_sec,
            },
            _ => Decision::GiveUp {
                reason: "start limit hit".into(),
            },
        };
    }
    if policy.mode == RestartMode::No || policy.mode == RestartMode::Unknown {
        return Decision::GiveUp {
            reason: "restart=no".into(),
        };
    }
    if rate.exceeded(policy.burst, policy.interval, now_secs()) {
        return Decision::GiveUp {
            reason: "rate limit exceeded".into(),
        };
    }
    let restart = match policy.mode {
        RestartMode::Always => true,
        RestartMode::OnSuccess => kind == ExitKind::Clean,
        RestartMode::OnFailure => matches!(kind, ExitKind::ExitCode | ExitKind::Signal),
        RestartMode::OnAbnormal => matches!(
            kind,
            ExitKind::Signal | ExitKind::Watchdog | ExitKind::Timeout | ExitKind::Abort
        ),
        RestartMode::OnWatchdog => kind == ExitKind::Watchdog,
        RestartMode::OnAbort => matches!(kind, ExitKind::Abort | ExitKind::Clean),
        RestartMode::OnStartLimitHit | RestartMode::No | RestartMode::Unknown => false,
    };
    if restart {
        Decision::Restart {
            delay: policy.restart_sec,
        }
    } else {
        Decision::GiveUp {
            reason: format!("mode {:?} doesn't cover {:?}", policy.mode, kind),
        }
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Minimal INI-ish unit property extraction for restart keys.
pub fn parse_unit_restart_props(text: &str) -> RestartPolicy {
    let mut p = RestartPolicy::default();
    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with('[') || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        // handle \ continuations minimally: skip
        let Some(eq) = line.find('=') else { continue };
        let k = line[..eq].trim();
        let v = line[eq + 1..].trim();
        match k {
            "Restart" => p.mode = RestartMode::parse(v),
            "RestartSec" => {
                if let Some(d) = parse_timespan(v) {
                    p.restart_sec = d;
                }
            }
            "RestartUSec" => {
                if let Ok(us) = v.parse::<u64>() {
                    p.restart_sec = Duration::from_micros(us);
                }
            }
            "StartLimitBurst" => p.burst = v.parse().unwrap_or(p.burst),
            "StartLimitIntervalSec" | "StartLimitIntervalUSec" => {
                if let Some(d) = parse_timespan(v) {
                    p.interval = d;
                }
            }
            _ => {}
        }
    }
    p
}

/// Read live policy via `systemctl show`.
pub fn live_policy(unit: &str) -> io::Result<RestartPolicy> {
    let bin = std::env::var("SIGMAOS_SYSTEMCTL").unwrap_or_else(|_| "systemctl".into());
    let out = Command::new(bin)
        .args([
            "show",
            unit,
            "-p",
            "Restart,RestartUSec,StartLimitBurst,StartLimitIntervalUSec",
            "--no-pager",
        ])
        .output()?;
    if !out.status.success() {
        return Err(io::Error::other(format!("systemctl show {unit} failed")));
    }
    let mut p = RestartPolicy::default();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let Some(eq) = line.find('=') else { continue };
        let (k, v) = (&line[..eq], &line[eq + 1..]);
        match k {
            "Restart" => p.mode = RestartMode::parse(v),
            "RestartUSec" => p.restart_sec = Duration::from_micros(v.parse().unwrap_or(100_000)),
            "StartLimitBurst" => p.burst = v.parse().unwrap_or(p.burst),
            "StartLimitIntervalUSec" => {
                p.interval = Duration::from_micros(v.parse().unwrap_or(10_000_000))
            }
            _ => {}
        }
    }
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timespan() {
        assert_eq!(parse_timespan("5"), Some(Duration::from_secs(5)));
        assert_eq!(parse_timespan("100ms"), Some(Duration::from_millis(100)));
        assert_eq!(parse_timespan("2min"), Some(Duration::from_secs(120)));
        assert_eq!(parse_timespan("1h"), Some(Duration::from_secs(3600)));
        assert_eq!(parse_timespan("bogus"), None);
    }

    #[test]
    fn modes() {
        assert_eq!(RestartMode::parse("always"), RestartMode::Always);
        assert_eq!(RestartMode::parse("on-failure"), RestartMode::OnFailure);
        assert_eq!(RestartMode::parse("garbage"), RestartMode::Unknown);
    }

    #[test]
    fn decide_always() {
        let p = RestartPolicy {
            mode: RestartMode::Always,
            ..Default::default()
        };
        let rate = RateLimit::default();
        assert!(matches!(
            decide(&p, ExitKind::Clean, &rate, false),
            Decision::Restart { .. }
        ));
        assert!(matches!(
            decide(&p, ExitKind::Signal, &rate, false),
            Decision::Restart { .. }
        ));
    }

    #[test]
    fn decide_on_failure() {
        let p = RestartPolicy {
            mode: RestartMode::OnFailure,
            ..Default::default()
        };
        let rate = RateLimit::default();
        assert!(matches!(
            decide(&p, ExitKind::ExitCode, &rate, false),
            Decision::Restart { .. }
        ));
        assert!(matches!(
            decide(&p, ExitKind::Clean, &rate, false),
            Decision::GiveUp { .. }
        ));
    }

    #[test]
    fn decide_no() {
        let p = RestartPolicy::default();
        let rate = RateLimit::default();
        assert!(matches!(
            decide(&p, ExitKind::Signal, &rate, false),
            Decision::GiveUp { .. }
        ));
    }

    #[test]
    fn rate_limit() {
        let p = RestartPolicy {
            mode: RestartMode::Always,
            burst: 3,
            interval: Duration::from_secs(10),
            ..Default::default()
        };
        let now = now_secs();
        let mut rate = RateLimit::default();
        rate.starts = vec![now - 1, now - 2, now - 3]; // 3 recent starts
        assert!(matches!(
            decide(&p, ExitKind::Clean, &rate, false),
            Decision::GiveUp { .. }
        ));
        // old starts don't count
        rate.starts = vec![now - 100];
        assert!(matches!(
            decide(&p, ExitKind::Clean, &rate, false),
            Decision::Restart { .. }
        ));
    }

    #[test]
    fn parse_unit_props() {
        let text = "[Unit]\nDescription=x\n[Service]\nRestart=on-failure\nRestartSec=5s\nStartLimitBurst=10\nStartLimitIntervalSec=1min\n";
        let p = parse_unit_restart_props(text);
        assert_eq!(p.mode, RestartMode::OnFailure);
        assert_eq!(p.restart_sec, Duration::from_secs(5));
        assert_eq!(p.burst, 10);
        assert_eq!(p.interval, Duration::from_secs(60));
    }

    #[test]
    fn live_policy_check() {
        if std::process::Command::new("systemctl")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        if let Ok(p) = live_policy("dbus.service") {
            eprintln!(
                "dbus restart policy: {:?} {:?} burst={}",
                p.mode, p.restart_sec, p.burst
            );
        }
    }
}
