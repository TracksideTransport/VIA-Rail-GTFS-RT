//! Service configuration from environment variables.
//!
//! Invariant: a `Config` that exists has passed every check below, so later code never
//! re-validates. An absent variable takes its default; a variable that is present but empty is an
//! error. Error messages name the variable and the reason and never echo URLs, user agents or
//! other free-form values (a URL could carry credentials); numeric values are echoed truncated.

use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use url::Url;

/// Validated service configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Address the HTTP server binds (`VIA_BIND_ADDR`).
    pub bind_addr: SocketAddr,
    /// Directory holding the generation store (`VIA_DATA_DIR`).
    pub data_dir: PathBuf,
    /// VIA Rail tracker JSON endpoint (`VIA_TRACKER_URL`).
    pub tracker_url: Url,
    /// VIA Rail static GTFS zip (`VIA_STATIC_URL`).
    pub static_url: Url,
    /// Tracker poll period (`VIA_POLL_SECS`).
    pub poll_interval: Duration,
    /// Static GTFS refresh period (`VIA_STATIC_SECS`).
    pub static_interval: Duration,
    /// Age after which tracker data is stale (`VIA_STALE_SECS`).
    pub stale_after: Duration,
    /// Maximum feed age for `/readyz` (`VIA_READY_SECS`).
    pub ready_max_age: Duration,
    /// Clock drift tolerated before a feed is suspect (`VIA_DRIFT_SECS`).
    pub drift_threshold: Duration,
    /// Generations kept on disk (`VIA_KEEP_GENERATIONS`).
    pub keep_generations: usize,
    /// `User-Agent` sent to VIA Rail (`VIA_USER_AGENT`).
    pub user_agent: String,
}

/// A configuration error naming the variable and why it was rejected.
///
/// The reason never contains a URL, a user agent or any other free-form value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError {
    var: &'static str,
    reason: String,
}

impl ConfigError {
    fn new(var: &'static str, reason: impl Into<String>) -> Self {
        Self {
            var,
            reason: reason.into(),
        }
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid {}: {}", self.var, self.reason)
    }
}

impl std::error::Error for ConfigError {}

const DEFAULT_TRACKER_URL: &str = "https://tsimobile.viarail.ca/data/allData.json";
const DEFAULT_STATIC_URL: &str = "https://www.viarail.ca/sites/all/files/gtfs/viarail.zip";
const DEFAULT_USER_AGENT: &str = concat!(
    "via-rail-gtfs-rt/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/TracksideTransport/VIA-Rail-GTFS-RT)"
);

/// Politeness floor for the tracker poll period, in seconds.
const MIN_POLL_SECS: u64 = 5;
/// Longest accepted duration, in seconds (365 days); keeps later time arithmetic far from overflow.
const MAX_SECS: u64 = 365 * 24 * 3600;
const MAX_USER_AGENT_LEN: usize = 200;
const MAX_ECHO: usize = 32;

/// Reads `var`: `None` if absent, an error if present but empty.
fn lookup(
    get: &dyn Fn(&str) -> Option<String>,
    var: &'static str,
) -> Result<Option<String>, ConfigError> {
    match get(var) {
        None => Ok(None),
        Some(v) if v.is_empty() => Err(ConfigError::new(
            var,
            "is set but empty; unset it to use the default",
        )),
        Some(v) => Ok(Some(v)),
    }
}

fn truncated(s: &str) -> String {
    let mut out: String = s.chars().take(MAX_ECHO).collect();
    if s.chars().count() > MAX_ECHO {
        out.push_str("...");
    }
    out
}

fn parse_u64(var: &'static str, raw: &str) -> Result<u64, ConfigError> {
    raw.parse::<u64>().map_err(|_| {
        ConfigError::new(
            var,
            format!(
                "`{}` is not a non-negative integer that fits in 64 bits",
                truncated(raw)
            ),
        )
    })
}

fn secs(
    get: &dyn Fn(&str) -> Option<String>,
    var: &'static str,
    default: u64,
    min: u64,
) -> Result<Duration, ConfigError> {
    let n = match lookup(get, var)? {
        None => default,
        Some(raw) => parse_u64(var, &raw)?,
    };
    if n < min {
        return Err(ConfigError::new(
            var,
            format!("must be at least {min} second(s), got {n}"),
        ));
    }
    if n > MAX_SECS {
        return Err(ConfigError::new(
            var,
            format!("must be at most {MAX_SECS} seconds"),
        ));
    }
    Ok(Duration::from_secs(n))
}

fn url(
    get: &dyn Fn(&str) -> Option<String>,
    var: &'static str,
    default: &str,
) -> Result<Url, ConfigError> {
    let raw = lookup(get, var)?.unwrap_or_else(|| default.to_owned());
    let parsed =
        Url::parse(&raw).map_err(|_| ConfigError::new(var, "is not a valid absolute URL"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(ConfigError::new(var, "scheme must be http or https"));
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(ConfigError::new(var, "has no host"));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(ConfigError::new(
            var,
            "must not contain credentials (user info)",
        ));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(ConfigError::new(
            var,
            "must not contain a query or fragment",
        ));
    }
    Ok(parsed)
}

/// Renders a URL as `scheme://host[:port]/path` only, dropping user info, query and fragment.
fn redacted(u: &Url) -> String {
    let mut out = format!("{}://{}", u.scheme(), u.host_str().unwrap_or(""));
    if let Some(port) = u.port() {
        out.push_str(&format!(":{port}"));
    }
    out.push_str(u.path());
    out
}

impl Config {
    /// Builds a configuration from a variable lookup.
    ///
    /// # Errors
    /// Returns a [`ConfigError`] naming the first variable that is present but empty, malformed
    /// or out of range: durations must be 1 s to 365 days (`VIA_DRIFT_SECS` may be 0;
    /// `VIA_POLL_SECS` must be at least 5), `VIA_KEEP_GENERATIONS` at least 2, URLs `http(s)` with
    /// a host, no credentials, no query and no fragment, and `VIA_USER_AGENT` printable ASCII of at most 200 characters.
    pub fn from_env(get: &dyn Fn(&str) -> Option<String>) -> Result<Config, ConfigError> {
        let bind_addr = match lookup(get, "VIA_BIND_ADDR")? {
            None => SocketAddr::from(([0, 0, 0, 0], 8080)),
            Some(raw) => raw.parse::<SocketAddr>().map_err(|_| {
                ConfigError::new("VIA_BIND_ADDR", "is not a socket address like 0.0.0.0:8080")
            })?,
        };
        let data_dir =
            PathBuf::from(lookup(get, "VIA_DATA_DIR")?.unwrap_or_else(|| "/data".to_owned()));
        let tracker_url = url(get, "VIA_TRACKER_URL", DEFAULT_TRACKER_URL)?;
        let static_url = url(get, "VIA_STATIC_URL", DEFAULT_STATIC_URL)?;
        let poll_interval = secs(get, "VIA_POLL_SECS", 30, MIN_POLL_SECS).map_err(|e| {
            if e.reason.starts_with("must be at least") {
                ConfigError::new(
                    e.var,
                    format!("must be at least {MIN_POLL_SECS} seconds (be polite to VIA Rail)"),
                )
            } else {
                e
            }
        })?;
        let static_interval = secs(get, "VIA_STATIC_SECS", 21_600, 1)?;
        let stale_after = secs(get, "VIA_STALE_SECS", 600, 1)?;
        let ready_max_age = secs(get, "VIA_READY_SECS", 300, 1)?;
        let drift_threshold = secs(get, "VIA_DRIFT_SECS", 600, 0)?;
        let keep_generations = match lookup(get, "VIA_KEEP_GENERATIONS")? {
            None => 20,
            Some(raw) => {
                let n = parse_u64("VIA_KEEP_GENERATIONS", &raw)?;
                usize::try_from(n)
                    .map_err(|_| ConfigError::new("VIA_KEEP_GENERATIONS", "is too large"))?
            }
        };
        if keep_generations < 2 {
            return Err(ConfigError::new(
                "VIA_KEEP_GENERATIONS",
                "must be at least 2",
            ));
        }
        let user_agent =
            lookup(get, "VIA_USER_AGENT")?.unwrap_or_else(|| DEFAULT_USER_AGENT.to_owned());
        if user_agent.len() > MAX_USER_AGENT_LEN {
            return Err(ConfigError::new(
                "VIA_USER_AGENT",
                format!("must be at most {MAX_USER_AGENT_LEN} characters"),
            ));
        }
        if !user_agent.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
            return Err(ConfigError::new(
                "VIA_USER_AGENT",
                "must be printable ASCII without control characters",
            ));
        }
        Ok(Config {
            bind_addr,
            data_dir,
            tracker_url,
            static_url,
            poll_interval,
            static_interval,
            stale_after,
            ready_max_age,
            drift_threshold,
            keep_generations,
            user_agent,
        })
    }

    /// Builds a configuration from the process environment.
    ///
    /// This is the only place the crate reads the process environment; a variable that is not
    /// valid Unicode is treated as absent.
    ///
    /// # Errors
    /// See [`Config::from_env`].
    pub fn from_process_env() -> Result<Config, ConfigError> {
        Config::from_env(&|k| std::env::var(k).ok())
    }

    /// One-line description for the startup log. URLs are printed as `scheme://host[:port]/path`
    /// only (no user info, query or fragment), in addition to validation rejecting those parts.
    #[must_use]
    pub fn summary(&self) -> String {
        format!(
            "bind={} data_dir={} tracker_url={} static_url={} poll={}s static_refresh={}s stale_after={}s \
             ready_max_age={}s drift={}s keep_generations={} user_agent={:?}",
            self.bind_addr,
            self.data_dir.display(),
            redacted(&self.tracker_url),
            redacted(&self.static_url),
            self.poll_interval.as_secs(),
            self.static_interval.as_secs(),
            self.stale_after.as_secs(),
            self.ready_max_age.as_secs(),
            self.drift_threshold.as_secs(),
            self.keep_generations,
            self.user_agent,
        )
    }
}

impl fmt::Display for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.summary())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let v: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| ((*k).into(), (*v).into()))
            .collect();
        move |k| v.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone())
    }

    fn err(pairs: &[(&str, &str)]) -> String {
        Config::from_env(&env(pairs))
            .expect_err("must be rejected")
            .to_string()
    }

    #[test]
    fn defaults_match_spec() {
        let c = Config::from_env(&env(&[])).unwrap();
        assert_eq!(c.bind_addr, "0.0.0.0:8080".parse().unwrap());
        assert_eq!(c.data_dir, PathBuf::from("/data"));
        assert_eq!(
            c.tracker_url.as_str(),
            "https://tsimobile.viarail.ca/data/allData.json"
        );
        assert_eq!(
            c.static_url.as_str(),
            "https://www.viarail.ca/sites/all/files/gtfs/viarail.zip"
        );
        assert_eq!(c.poll_interval, Duration::from_secs(30));
        assert_eq!(c.static_interval, Duration::from_secs(21600));
        assert_eq!(c.stale_after, Duration::from_secs(600));
        assert_eq!(c.ready_max_age, Duration::from_secs(300));
        assert_eq!(c.drift_threshold, Duration::from_secs(600));
        assert_eq!(c.keep_generations, 20);
        assert_eq!(
            c.user_agent,
            format!(
                "via-rail-gtfs-rt/{} (+https://github.com/TracksideTransport/VIA-Rail-GTFS-RT)",
                env!("CARGO_PKG_VERSION")
            )
        );
        assert!(c.summary().contains("0.0.0.0:8080"));
        assert_eq!(c.to_string(), c.summary());
    }

    #[test]
    fn overrides_parse() {
        let c = Config::from_env(&env(&[
            ("VIA_BIND_ADDR", "127.0.0.1:9000"),
            ("VIA_DATA_DIR", "/tmp/x"),
            ("VIA_TRACKER_URL", "http://localhost:1/t.json"),
            ("VIA_STATIC_URL", "https://example.test/g.zip"),
            ("VIA_POLL_SECS", "10"),
            ("VIA_STATIC_SECS", "60"),
            ("VIA_STALE_SECS", "90"),
            ("VIA_READY_SECS", "45"),
            ("VIA_DRIFT_SECS", "7"),
            ("VIA_KEEP_GENERATIONS", "3"),
            ("VIA_USER_AGENT", "test-agent/1"),
        ]))
        .unwrap();
        assert_eq!(c.bind_addr, "127.0.0.1:9000".parse().unwrap());
        assert_eq!(c.data_dir, PathBuf::from("/tmp/x"));
        assert_eq!(c.tracker_url.scheme(), "http");
        assert_eq!(c.poll_interval, Duration::from_secs(10));
        assert_eq!(c.static_interval, Duration::from_secs(60));
        assert_eq!(c.stale_after, Duration::from_secs(90));
        assert_eq!(c.ready_max_age, Duration::from_secs(45));
        assert_eq!(c.drift_threshold, Duration::from_secs(7));
        assert_eq!(c.keep_generations, 3);
        assert_eq!(c.user_agent, "test-agent/1");
    }

    #[test]
    fn zero_poll_rejected() {
        let e = err(&[("VIA_POLL_SECS", "0")]);
        assert!(e.contains("VIA_POLL_SECS"), "{e}");
    }

    #[test]
    fn poll_below_five_rejected_and_five_accepted() {
        let e = err(&[("VIA_POLL_SECS", "4")]);
        assert!(
            e.contains("VIA_POLL_SECS") && e.contains("at least 5"),
            "{e}"
        );
        let c = Config::from_env(&env(&[("VIA_POLL_SECS", "5")])).unwrap();
        assert_eq!(c.poll_interval, Duration::from_secs(5));
    }

    #[test]
    fn zero_other_durations_rejected() {
        for v in ["VIA_STATIC_SECS", "VIA_STALE_SECS", "VIA_READY_SECS"] {
            assert!(err(&[(v, "0")]).contains(v));
        }
        // Zero drift is a legal (strict) threshold.
        let c = Config::from_env(&env(&[("VIA_DRIFT_SECS", "0")])).unwrap();
        assert_eq!(c.drift_threshold, Duration::ZERO);
    }

    #[test]
    fn keep_generations_bounds() {
        assert!(err(&[("VIA_KEEP_GENERATIONS", "1")]).contains("VIA_KEEP_GENERATIONS"));
        assert_eq!(
            Config::from_env(&env(&[("VIA_KEEP_GENERATIONS", "2")]))
                .unwrap()
                .keep_generations,
            2
        );
    }

    #[test]
    fn bad_url_rejected() {
        for var in ["VIA_TRACKER_URL", "VIA_STATIC_URL"] {
            for bad in [
                "not a url",
                "file:///x",
                "ftp://x/y",
                "https://",
                "mailto:a@b.c",
            ] {
                let e = err(&[(var, bad)]);
                assert!(e.contains(var), "{var} {bad}: {e}");
            }
        }
    }

    #[test]
    fn credentials_in_url_rejected_without_echo() {
        let e = err(&[(
            "VIA_TRACKER_URL",
            "https://user:hunter2secret@example.test/x",
        )]);
        assert!(e.contains("VIA_TRACKER_URL"), "{e}");
        assert!(!e.contains("hunter2secret") && !e.contains("user:"), "{e}");
        let e = err(&[("VIA_STATIC_URL", "https://tokenonly@example.test/x")]);
        assert!(!e.contains("tokenonly"), "{e}");
    }

    #[test]
    fn empty_present_vars_rejected() {
        for v in [
            "VIA_BIND_ADDR",
            "VIA_DATA_DIR",
            "VIA_TRACKER_URL",
            "VIA_STATIC_URL",
            "VIA_POLL_SECS",
            "VIA_STATIC_SECS",
            "VIA_STALE_SECS",
            "VIA_READY_SECS",
            "VIA_DRIFT_SECS",
            "VIA_KEEP_GENERATIONS",
            "VIA_USER_AGENT",
        ] {
            assert!(err(&[(v, "")]).contains(v), "{v}");
        }
    }

    #[test]
    fn bad_numbers_rejected() {
        for bad in ["abc", "-1", "1.5", "99999999999999999999999999", " 30"] {
            let e = err(&[("VIA_STALE_SECS", bad)]);
            assert!(e.contains("VIA_STALE_SECS"), "{bad}: {e}");
        }
        let e = err(&[("VIA_KEEP_GENERATIONS", "-3")]);
        assert!(e.contains("VIA_KEEP_GENERATIONS"), "{e}");
    }

    #[test]
    fn huge_seconds_rejected_and_long_value_truncated() {
        assert!(err(&[("VIA_STALE_SECS", "31536001")]).contains("VIA_STALE_SECS"));
        let long = "9".repeat(500);
        let e = err(&[("VIA_STALE_SECS", &long)]);
        assert!(e.len() < 200, "{}", e.len());
    }

    #[test]
    fn user_agent_rules() {
        assert!(err(&[("VIA_USER_AGENT", "a\nb")]).contains("VIA_USER_AGENT"));
        assert!(err(&[("VIA_USER_AGENT", "a\tb")]).contains("VIA_USER_AGENT"));
        assert!(err(&[("VIA_USER_AGENT", "caf\u{e9}")]).contains("VIA_USER_AGENT"));
        let long = "a".repeat(201);
        assert!(err(&[("VIA_USER_AGENT", &long)]).contains("VIA_USER_AGENT"));
        let ok = "a".repeat(200);
        assert_eq!(
            Config::from_env(&env(&[("VIA_USER_AGENT", &ok)]))
                .unwrap()
                .user_agent
                .len(),
            200
        );
    }

    #[test]
    fn bad_bind_addr_named() {
        let e = err(&[("VIA_BIND_ADDR", "localhost")]);
        assert!(e.contains("VIA_BIND_ADDR"), "{e}");
        assert!(err(&[("VIA_BIND_ADDR", "0.0.0.0:99999")]).contains("VIA_BIND_ADDR"));
    }

    #[test]
    fn url_query_and_fragment_rejected_without_echo() {
        let e = err(&[("VIA_TRACKER_URL", "https://host.test/x?token=abc")]);
        assert!(e.contains("VIA_TRACKER_URL"), "{e}");
        assert!(!e.contains("token") && !e.contains("abc"), "{e}");
        assert!(err(&[("VIA_STATIC_URL", "https://host.test/x?")]).contains("VIA_STATIC_URL"));
        assert!(err(&[("VIA_STATIC_URL", "https://host.test/x#frag")]).contains("VIA_STATIC_URL"));
    }

    #[test]
    fn summary_prints_scheme_host_port_path_only() {
        let c = Config::from_env(&env(&[(
            "VIA_TRACKER_URL",
            "http://host.test:8081/a/b.json",
        )]))
        .unwrap();
        let s = c.summary();
        assert!(
            s.contains("tracker_url=http://host.test:8081/a/b.json "),
            "{s}"
        );
        assert!(!s.contains('?') && !s.contains('#'), "{s}");
        // Belt and braces: even a Config built by hand with a query cannot leak it.
        let mut c = c;
        c.static_url = Url::parse("https://u:p@host.test/z?token=abc#f").unwrap();
        let s = c.summary();
        assert!(s.contains("static_url=https://host.test/z "), "{s}");
        assert!(!s.contains("token") && !s.contains("u:p"), "{s}");
    }
}
