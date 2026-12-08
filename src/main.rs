#![forbid(unsafe_code)]
//! SigmaOS-service-restart — systemd Restart= policy CLI.
//!
//! Commands:
//!   policy <unit>          show restart policy (live via systemctl or file)
//!   decide <mode> <exit>   simulate a decision (mode: always/on-failure/...;
//!                          exit: clean/exit-code/signal/watchdog/abort/timeout)
//!   parse <file>           parse restart props from a unit file
//!   timespan <value>       parse a systemd time span
//!
//! Env: SIGMAOS_SYSTEMCTL.

use std::process::ExitCode;

use service_restart::{
    decide, live_policy, parse_timespan, parse_unit_restart_props, Decision, ExitKind, RateLimit,
    RestartMode, RestartPolicy,
};

fn fail(msg: impl std::fmt::Display) -> ExitCode {
    eprintln!("sigmaos-service-restart: {msg}");
    ExitCode::from(1)
}

fn usage() -> ExitCode {
    eprintln!("usage: sigmaos-service-restart <policy|decide|parse|timespan> ...");
    ExitCode::from(2)
}

fn exit_kind(s: &str) -> Option<ExitKind> {
    Some(match s {
        "clean" => ExitKind::Clean,
        "exit-code" | "exitcode" | "failure" => ExitKind::ExitCode,
        "signal" => ExitKind::Signal,
        "watchdog" => ExitKind::Watchdog,
        "abort" => ExitKind::Abort,
        "timeout" => ExitKind::Timeout,
        _ => return None,
    })
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first() else {
        return usage();
    };
    match cmd.as_str() {
        "policy" => {
            let Some(u) = args.get(1) else { return usage() };
            // try live first, fall back to unit file search
            match live_policy(u) {
                Ok(p) => print_policy(&p),
                Err(_) => {
                    // search common unit dirs for the file
                    let name = u.strip_suffix(".service").unwrap_or(u);
                    for dir in [
                        "/etc/systemd/system",
                        "/run/systemd/system",
                        "/usr/lib/systemd/system",
                        "/lib/systemd/system",
                    ] {
                        for cand in [format!("{dir}/{u}"), format!("{dir}/{name}.service")] {
                            if let Ok(text) = std::fs::read_to_string(&cand) {
                                print_policy(&parse_unit_restart_props(&text));
                                return ExitCode::SUCCESS;
                            }
                        }
                    }
                    return fail(format!("cannot find policy for {u}"));
                }
            }
            ExitCode::SUCCESS
        }
        "decide" => {
            let (Some(m), Some(e)) = (args.get(1), args.get(2)) else {
                return usage();
            };
            let mode = RestartMode::parse(m);
            let Some(kind) = exit_kind(e) else {
                return fail(format!("unknown exit kind {e}"));
            };
            let p = RestartPolicy {
                mode,
                ..Default::default()
            };
            match decide(&p, kind, &RateLimit::default(), false) {
                Decision::Restart { delay } => {
                    println!("restart after {}ms", delay.as_millis());
                    ExitCode::SUCCESS
                }
                Decision::GiveUp { reason } => {
                    println!("give up: {reason}");
                    ExitCode::from(1)
                }
            }
        }
        "parse" => {
            let Some(f) = args.get(1) else { return usage() };
            match std::fs::read_to_string(f) {
                Ok(text) => {
                    print_policy(&parse_unit_restart_props(&text));
                    ExitCode::SUCCESS
                }
                Err(e) => fail(e),
            }
        }
        "timespan" => {
            let Some(v) = args.get(1) else { return usage() };
            match parse_timespan(v) {
                Some(d) => {
                    println!("{}", d.as_secs_f64());
                    ExitCode::SUCCESS
                }
                None => fail(format!("invalid timespan {v}")),
            }
        }
        _ => usage(),
    }
}

fn print_policy(p: &RestartPolicy) {
    println!("mode: {:?}", p.mode);
    println!("restart_sec: {}ms", p.restart_sec.as_millis());
    println!("burst: {} per {}s", p.burst, p.interval.as_secs());
}
