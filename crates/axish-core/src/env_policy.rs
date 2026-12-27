use std::collections::{BTreeMap, HashSet};

use crate::config::ConfigError;

/// Default inheritance mode for subprocess environments.
pub const DEFAULT_ENV_INHERIT: &str = "all";

/// Valid values for `env_inherit`.
pub const VALID_ENV_INHERIT: &[&str] = &["all", "core", "none"];

/// Default case-insensitive wildcard patterns stripped from inherited host environments.
pub const DEFAULT_ENV_EXCLUDES: &[&str] = &["*KEY*", "*SECRET*", "*TOKEN*"];

/// Essential Windows environment variables preserved in `core` inheritance mode.
/// Modeled on `WINDOWS_CORE_ENV_VARS` in OpenAI Codex `shell_environment.rs`.
pub const WINDOWS_CORE_ENV_VARS: &[&str] = &[
    "PATH",
    "PATHEXT",
    "SYSTEMROOT",
    "COMSPEC",
    "TEMP",
    "TMP",
    "USERPROFILE",
    "USERNAME",
    "HOMEDRIVE",
    "HOMEPATH",
    "LOCALAPPDATA",
    "APPDATA",
    "PROGRAMDATA",
    "WINDIR",
    "OS",
];

/// Controls how host environment variables are inherited by subprocesses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EnvInherit {
    /// Inherit all host variables (subject to excludes / include_only).
    #[default]
    All,
    /// Inherit essential Windows core variables plus any `env_include_only` matches.
    Core,
    /// Inherit no host variables; pass only `env_set` and per-call `env` overrides.
    None,
}

impl EnvInherit {
    pub fn parse(raw: &str) -> Result<Self, ConfigError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "all" => Ok(Self::All),
            "core" => Ok(Self::Core),
            "none" => Ok(Self::None),
            _ => Err(ConfigError::Invalid(format!(
                "invalid env_inherit '{raw}'; expected one of: {}",
                VALID_ENV_INHERIT.join(", ")
            ))),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Core => "core",
            Self::None => "none",
        }
    }
}

/// Policy controlling how subprocess environments are constructed from the host environment.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ShellEnvironmentPolicy {
    pub inherit: EnvInherit,
    pub ignore_default_excludes: bool,
    pub exclude: Vec<String>,
    pub include_only: Vec<String>,
    pub set: BTreeMap<String, String>,
}

impl ShellEnvironmentPolicy {
    /// Applies this policy to `host_env` and then merges optional per-call `overrides` on top.
    ///
    /// All variable name comparisons and overrides are ASCII case-insensitive to match Windows
    /// process environment semantics.
    pub fn apply(
        &self,
        host_env: &BTreeMap<String, String>,
        overrides: Option<&BTreeMap<String, String>>,
    ) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();

        // Lower-case names already in `out`: only a repeated one needs the search through it.
        let mut names = HashSet::with_capacity(host_env.len());
        let mut inherit = |out: &mut BTreeMap<String, String>, k: &String, v: &String| {
            if names.insert(k.to_ascii_lowercase()) {
                out.insert(k.clone(), v.clone());
            } else {
                insert_env_case_insensitive(out, k.clone(), v.clone());
            }
        };

        match self.inherit {
            EnvInherit::All => {
                for (k, v) in host_env {
                    if !self.include_only.is_empty() && !matches_any_pattern(&self.include_only, k)
                    {
                        continue;
                    }
                    if !self.ignore_default_excludes && matches_default_excludes(k) {
                        continue;
                    }
                    if matches_any_pattern(&self.exclude, k) {
                        continue;
                    }
                    inherit(&mut out, k, v);
                }
            }
            EnvInherit::Core => {
                for (k, v) in host_env {
                    let allowed = is_windows_core_var(k)
                        || (!self.include_only.is_empty()
                            && matches_any_pattern(&self.include_only, k));
                    if !allowed {
                        continue;
                    }
                    if !self.ignore_default_excludes && matches_default_excludes(k) {
                        continue;
                    }
                    if matches_any_pattern(&self.exclude, k) {
                        continue;
                    }
                    inherit(&mut out, k, v);
                }
            }
            EnvInherit::None => {}
        }

        // Apply static policy overrides after host filtering.
        for (k, v) in &self.set {
            insert_env_case_insensitive(&mut out, k.clone(), v.clone());
        }

        // Apply explicit per-call overrides (e.g. MCP `exec` `env`) last.
        if let Some(ov) = overrides {
            for (k, v) in ov {
                insert_env_case_insensitive(&mut out, k.clone(), v.clone());
            }
        }

        out
    }
}

/// Inserts `(key, value)` into `map`, replacing any existing key that matches `key`
/// ASCII case-insensitively so Windows process blocks never receive duplicate case variants.
pub fn insert_env_case_insensitive(map: &mut BTreeMap<String, String>, key: String, value: String) {
    let existing = map
        .keys()
        .find(|existing| existing.eq_ignore_ascii_case(&key))
        .cloned();
    if let Some(old_key) = existing {
        map.remove(&old_key);
    }
    map.insert(key, value);
}

/// Returns true if `name` is one of the essential Windows core environment variables
/// (ASCII case-insensitive).
pub fn is_windows_core_var(name: &str) -> bool {
    WINDOWS_CORE_ENV_VARS
        .iter()
        .any(|core| core.eq_ignore_ascii_case(name))
}

/// Returns true if `name` matches any of the default secret exclusion patterns
/// (`*KEY*`, `*SECRET*`, `*TOKEN*`), ASCII case-insensitively.
pub fn matches_default_excludes(name: &str) -> bool {
    DEFAULT_ENV_EXCLUDES
        .iter()
        .any(|pat| wildcard_match_ascii_icase(pat, name))
}

/// Returns true if `name` matches any wildcard pattern in `patterns` (ASCII case-insensitive).
pub fn matches_any_pattern(patterns: &[String], name: &str) -> bool {
    patterns
        .iter()
        .any(|pat| wildcard_match_ascii_icase(pat, name))
}

/// Matches `text` against a glob `pattern` supporting `*` (0+ chars) and `?` (1 char),
/// comparing ASCII letters case-insensitively.
pub fn wildcard_match_ascii_icase(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().map(|c| c.to_ascii_lowercase()).collect();
    let t: Vec<char> = text.chars().map(|c| c.to_ascii_lowercase()).collect();

    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_idx: Option<usize> = None;
    let mut match_idx = 0usize;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(s) = star_idx {
            pi = s + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }

    pi == p.len()
}

/// Validates an environment variable name: rejects empty names, `=`, and NUL bytes.
pub fn validate_env_var_name(name: &str) -> Result<(), ConfigError> {
    if name.is_empty() {
        return Err(ConfigError::Invalid(
            "environment variable name cannot be empty".to_string(),
        ));
    }
    if name.contains('=') {
        return Err(ConfigError::Invalid(format!(
            "environment variable name '{name}' cannot contain '='"
        )));
    }
    if name.contains('\0') {
        return Err(ConfigError::Invalid(
            "environment variable name cannot contain NUL bytes".to_string(),
        ));
    }
    Ok(())
}

/// Validates an environment variable value: rejects NUL bytes.
pub fn validate_env_var_value(name: &str, value: &str) -> Result<(), ConfigError> {
    if value.contains('\0') {
        return Err(ConfigError::Invalid(format!(
            "environment variable '{name}' value cannot contain NUL bytes"
        )));
    }
    Ok(())
}

/// Validates all keys and values in an environment override map.
pub fn validate_env_overrides(overrides: &BTreeMap<String, String>) -> Result<(), ConfigError> {
    for (k, v) in overrides {
        validate_env_var_name(k)?;
        validate_env_var_value(k, v)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    #[test]
    fn default_policy_strips_key_secret_token_case_insensitively() {
        let host = map(&[
            ("PATH", r"C:\Windows\System32"),
            ("SYSTEMROOT", r"C:\Windows"),
            ("TEMP", r"C:\Temp"),
            ("OPENAI_API_KEY", "sk-123"),
            ("github_token", "ghp_abc"),
            ("Aws_Secret_Access_Key", "wJalr"),
            ("MY_CUSTOM_VAR", "hello"),
        ]);

        let policy = ShellEnvironmentPolicy::default();
        let filtered = policy.apply(&host, None);

        assert_eq!(
            filtered.get("PATH").map(String::as_str),
            Some(r"C:\Windows\System32")
        );
        assert_eq!(
            filtered.get("SYSTEMROOT").map(String::as_str),
            Some(r"C:\Windows")
        );
        assert_eq!(filtered.get("TEMP").map(String::as_str), Some(r"C:\Temp"));
        assert_eq!(
            filtered.get("MY_CUSTOM_VAR").map(String::as_str),
            Some("hello")
        );
        assert!(!filtered.contains_key("OPENAI_API_KEY"));
        assert!(!filtered.contains_key("github_token"));
        assert!(!filtered.contains_key("Aws_Secret_Access_Key"));
    }

    #[test]
    fn ignore_default_excludes_preserves_secret_named_vars() {
        let host = map(&[
            ("OPENAI_API_KEY", "sk-123"),
            ("GITHUB_TOKEN", "ghp_abc"),
            ("AWS_SECRET_ACCESS_KEY", "wJalr"),
        ]);

        let policy = ShellEnvironmentPolicy {
            ignore_default_excludes: true,
            ..Default::default()
        };
        let filtered = policy.apply(&host, None);

        assert_eq!(filtered.len(), 3);
        assert_eq!(
            filtered.get("OPENAI_API_KEY").map(String::as_str),
            Some("sk-123")
        );
    }

    #[test]
    fn core_mode_preserves_windows_core_vars_and_drops_others() {
        let mut host = BTreeMap::new();
        for &v in WINDOWS_CORE_ENV_VARS {
            host.insert(v.to_string(), format!("val_{v}"));
        }
        host.insert("CUSTOM_FOO".to_string(), "drop_me".to_string());
        host.insert("RUST_LOG".to_string(), "debug".to_string());
        host.insert("OPENAI_API_KEY".to_string(), "sk-secret".to_string());

        let policy = ShellEnvironmentPolicy {
            inherit: EnvInherit::Core,
            include_only: vec!["rust_*".to_string()],
            set: map(&[("STATIC_VAR", "1")]),
            ..Default::default()
        };
        let filtered = policy.apply(&host, None);

        for &v in WINDOWS_CORE_ENV_VARS {
            assert_eq!(
                filtered.get(v).map(String::as_str),
                Some(format!("val_{v}").as_str()),
                "missing core var {v}"
            );
        }
        assert_eq!(filtered.get("RUST_LOG").map(String::as_str), Some("debug"));
        assert_eq!(filtered.get("STATIC_VAR").map(String::as_str), Some("1"));
        assert!(!filtered.contains_key("CUSTOM_FOO"));
        assert!(!filtered.contains_key("OPENAI_API_KEY"));
    }

    #[test]
    fn none_mode_passes_only_env_set_and_per_call_overrides() {
        let host = map(&[
            ("PATH", r"C:\Windows\System32"),
            ("SYSTEMROOT", r"C:\Windows"),
            ("OPENAI_API_KEY", "sk-123"),
        ]);

        let policy = ShellEnvironmentPolicy {
            inherit: EnvInherit::None,
            set: map(&[("FROM_SET", "a"), ("SHARED", "from_set")]),
            ..Default::default()
        };
        let overrides = map(&[("shared", "from_call"), ("FOO", "bar")]);
        let filtered = policy.apply(&host, Some(&overrides));

        assert_eq!(filtered.len(), 3);
        assert_eq!(filtered.get("FROM_SET").map(String::as_str), Some("a"));
        assert_eq!(
            filtered.get("shared").map(String::as_str),
            Some("from_call")
        );
        assert!(!filtered.contains_key("SHARED"));
        assert_eq!(filtered.get("FOO").map(String::as_str), Some("bar"));
        assert!(!filtered.contains_key("PATH"));
    }

    #[test]
    fn custom_exclude_and_include_only_work_case_insensitively() {
        let host = map(&[
            ("APP_ENV", "prod"),
            ("APP_DEBUG", "1"),
            ("OTHER_VAR", "x"),
            ("APP_TOKEN", "secret"),
        ]);

        let policy = ShellEnvironmentPolicy {
            inherit: EnvInherit::All,
            ignore_default_excludes: false,
            exclude: vec!["app_debug".to_string()],
            include_only: vec!["APP_*".to_string()],
            set: BTreeMap::new(),
        };
        let filtered = policy.apply(&host, None);

        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered.get("APP_ENV").map(String::as_str), Some("prod"));
    }

    #[test]
    fn per_call_overrides_apply_after_host_filtering() {
        let host = map(&[
            ("PATH", r"C:\Windows"),
            ("OPENAI_API_KEY", "host-secret"),
            ("FOO", "host-foo"),
        ]);
        let overrides = map(&[("foo", "call-foo"), ("BAR", "baz")]);

        let policy = ShellEnvironmentPolicy::default();
        let filtered = policy.apply(&host, Some(&overrides));

        assert!(!filtered.contains_key("OPENAI_API_KEY"));
        assert!(!filtered.contains_key("FOO"));
        assert_eq!(filtered.get("foo").map(String::as_str), Some("call-foo"));
        assert_eq!(filtered.get("BAR").map(String::as_str), Some("baz"));
    }

    #[test]
    fn wildcard_matching_handles_stars_questions_and_case() {
        assert!(wildcard_match_ascii_icase("*key*", "OPENAI_API_KEY"));
        assert!(wildcard_match_ascii_icase("*key*", "key"));
        assert!(wildcard_match_ascii_icase("foo?bar", "FOOXBAR"));
        assert!(!wildcard_match_ascii_icase("foo?bar", "FOOBAR"));
        assert!(wildcard_match_ascii_icase("a*b*c", "AxxByyC"));
        assert!(!wildcard_match_ascii_icase("a*b*c", "AxxByyD"));
    }

    #[test]
    fn validate_env_overrides_rejects_empty_equals_and_nul() {
        assert!(validate_env_var_name("").is_err());
        assert!(validate_env_var_name("FOO=BAR").is_err());
        assert!(validate_env_var_name("FOO\0BAR").is_err());
        assert!(validate_env_var_value("FOO", "val\0ue").is_err());
        assert!(validate_env_var_name("VALID_NAME_1").is_ok());
        assert!(validate_env_var_value("VALID_NAME_1", "a=b").is_ok());
    }
}
