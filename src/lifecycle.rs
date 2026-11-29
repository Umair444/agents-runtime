//! How long an agent's harness session stays alive. One pure function decides, so a policy is a branch here, never a
//! change to the loop that applies it (dispatch::reconcile). A process lives while any session in it is kept.

use std::time::Duration;

/// An agent's `keep` (rt.agent.keep).
#[derive(Clone, Debug, PartialEq)]
pub enum Keep {
    /// torn down when its turn ends: the least compute, a cold start on every wake
    Turn,
    /// kept warm this long after its last turn ends
    Idle(Duration),
    /// started eagerly, never reaped, restarted if it dies; only a stop ends it (run and forget)
    Forever,
    /// the runtime chooses the window from host pressure
    Auto,
}

impl Keep {
    /// `None` is the runtime's default window. A malformed value is refused at the door (hub, CHECK constraint); one
    /// that still reaches here reads as the default, never as forever.
    pub fn parse(s: Option<&str>, default_idle: Duration) -> Keep {
        match s {
            Some("turn") => Keep::Turn,
            Some("forever") => Keep::Forever,
            Some("auto") => Keep::Auto,
            Some(n) => n.parse::<u64>().map(|n| Keep::Idle(Duration::from_secs(n))).unwrap_or(Keep::Idle(default_idle)),
            None => Keep::Idle(default_idle),
        }
    }

    pub fn valid(s: &str) -> bool {
        matches!(s, "turn" | "forever" | "auto") || (!s.is_empty() && s.len() <= 9 && s.bytes().all(|b| b.is_ascii_digit()))
    }
}

/// Is `path` an absolute directory path under one of the operator's roots (ARUN_WORKSPACE_ROOTS, ':'-separated)?
/// No root declared = no override is allowed. Lexical: '..' and relative paths are refused outright.
pub fn workspace_allowed(path: &str, roots: &str) -> bool {
    let p = std::path::Path::new(path);
    if !p.is_absolute() || p.components().any(|c| matches!(c, std::path::Component::ParentDir | std::path::Component::CurDir)) {
        return false;
    }
    roots.split(':').filter(|r| r.starts_with('/') && r.len() > 1).any(|r| p.starts_with(std::path::Path::new(r)) && p != std::path::Path::new(r))
}

/// What the host can spare, read once per reconcile pass.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Host {
    /// 1-minute load average per CPU (1.0 = every core busy)
    pub load: f64,
    /// MemAvailable / MemTotal
    pub mem_free: f64,
}

impl Host {
    pub fn read() -> Host {
        let cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1) as f64;
        let load = std::fs::read_to_string("/proc/loadavg").ok().and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok()).unwrap_or(0.0) / cpus;
        let mem = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
        let kb = |k: &str| mem.lines().find(|l| l.starts_with(k)).and_then(|l| l.split_whitespace().nth(1)?.parse::<f64>().ok());
        let mem_free = match (kb("MemAvailable:"), kb("MemTotal:")) {
            (Some(a), Some(t)) if t > 0.0 => a / t,
            _ => 1.0,
        };
        Host { load, mem_free }
    }

    /// Under pressure: memory nearly gone or the CPUs oversubscribed. Warm sessions are what a host gives up first.
    pub fn pressed(&self) -> bool {
        self.mem_free < 0.10 || self.load > 1.5
    }
}

/// One session, as the reconciler sees it.
#[derive(Clone, Copy, Debug)]
pub struct Sess {
    /// a prompt is in flight
    pub busy: bool,
    /// since its last turn ended (or since it opened, if none has)
    pub idle: Duration,
    /// the agent was stopped by its client or the operator
    pub stopped: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Decision {
    Keep,
    Drop(&'static str),
}

/// Keep or drop one session. A busy session is never dropped here (a stop fences its turn first; the next pass drops it).
pub fn decide(keep: &Keep, s: Sess, host: Host, default_idle: Duration) -> Decision {
    if s.busy {
        return Decision::Keep;
    }
    if s.stopped {
        return Decision::Drop("stopped");
    }
    let window = match keep {
        Keep::Forever => return Decision::Keep,
        Keep::Turn => Duration::ZERO,
        Keep::Idle(d) => *d,
        // auto: the default window on a quiet host, a short one under pressure. The seam for cost-aware policy: a
        // session whose rebuild costs more tokens than its warm memory costs compute is worth keeping longer.
        Keep::Auto if host.pressed() => Duration::from_secs(60).min(default_idle),
        Keep::Auto => default_idle,
    };
    if s.idle >= window {
        Decision::Drop(match keep {
            Keep::Turn => "turn ended",
            Keep::Auto if host.pressed() => "idle under host pressure",
            _ => "idle",
        })
    } else {
        Decision::Keep
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const D: Duration = Duration::from_secs(600);
    const QUIET: Host = Host { load: 0.2, mem_free: 0.6 };
    const HOT: Host = Host { load: 2.0, mem_free: 0.6 };
    fn s(busy: bool, idle: u64, stopped: bool) -> Sess {
        Sess { busy, idle: Duration::from_secs(idle), stopped }
    }

    #[test]
    fn parse_and_validate() {
        assert_eq!(Keep::parse(None, D), Keep::Idle(D));
        assert_eq!(Keep::parse(Some("turn"), D), Keep::Turn);
        assert_eq!(Keep::parse(Some("forever"), D), Keep::Forever);
        assert_eq!(Keep::parse(Some("auto"), D), Keep::Auto);
        assert_eq!(Keep::parse(Some("3600"), D), Keep::Idle(Duration::from_secs(3600)));
        assert_eq!(Keep::parse(Some("bogus"), D), Keep::Idle(D), "a malformed value is the default, never forever");
        for ok in ["turn", "forever", "auto", "0", "86400"] {
            assert!(Keep::valid(ok), "{ok}");
        }
        for bad in ["", "-1", "1h", "Forever", "1234567890", " 60"] {
            assert!(!Keep::valid(bad), "{bad}");
        }
    }

    #[test]
    fn decisions() {
        assert_eq!(decide(&Keep::Forever, s(false, 1_000_000, false), HOT, D), Decision::Keep);
        assert_eq!(decide(&Keep::Forever, s(false, 0, true), QUIET, D), Decision::Drop("stopped"), "stop beats forever");
        assert_eq!(decide(&Keep::Forever, s(true, 0, true), QUIET, D), Decision::Keep, "a busy session is fenced first, dropped next pass");
        assert_eq!(decide(&Keep::Turn, s(false, 0, false), QUIET, D), Decision::Drop("turn ended"));
        assert_eq!(decide(&Keep::Turn, s(true, 0, false), QUIET, D), Decision::Keep);
        assert_eq!(decide(&Keep::Idle(Duration::from_secs(30)), s(false, 29, false), QUIET, D), Decision::Keep);
        assert_eq!(decide(&Keep::Idle(Duration::from_secs(30)), s(false, 30, false), QUIET, D), Decision::Drop("idle"));
        assert_eq!(decide(&Keep::Auto, s(false, 120, false), QUIET, D), Decision::Keep);
        assert_eq!(decide(&Keep::Auto, s(false, 120, false), HOT, D), Decision::Drop("idle under host pressure"));
        assert_eq!(decide(&Keep::Auto, s(false, 600, false), QUIET, D), Decision::Drop("idle"));
    }

    #[test]
    fn workspace_roots() {
        let roots = "/srv/org/homes:/data/ws";
        assert!(workspace_allowed("/srv/org/homes/seed", roots));
        assert!(workspace_allowed("/data/ws/a/b", roots));
        assert!(!workspace_allowed("/srv/org/homes", roots), "the root itself is no agent's home");
        assert!(!workspace_allowed("/srv/org/homesick/x", roots), "a prefix that is not a path component");
        assert!(!workspace_allowed("/srv/org/homes/../../etc", roots));
        assert!(!workspace_allowed("srv/org/homes/seed", roots));
        assert!(!workspace_allowed("/etc", roots));
        assert!(!workspace_allowed("/srv/org/homes/seed", ""), "no root declared: no override");
    }

    #[test]
    fn host_reads_something_sane() {
        let h = Host::read();
        assert!(h.load >= 0.0 && (0.0..=1.0).contains(&h.mem_free), "{h:?}");
    }
}
