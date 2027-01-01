//! PostgreSQL-compatible session GUC state, validation, and transactional `SET LOCAL` stack.

use std::time::Duration;

use rizzdb_core::{Error, Result};

use super::MAX_GUC_VALUE_BYTES;
use crate::guc_sql::parse_pg_startup_options;

/// Mutable PostgreSQL session GUC values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GucValues {
    /// Client-reported `application_name`.
    pub application_name: String,
    /// Client character encoding (`UTF8`).
    pub client_encoding: String,
    /// `DateStyle` setting.
    pub date_style: String,
    /// `IntervalStyle` setting.
    pub interval_style: String,
    /// `TimeZone` display setting (`SHOW TimeZone`).
    pub time_zone: String,
    /// Parsed active session [`rizzdb_core::TimeZone`] (`docs/internals/sql-and-types.md`).
    pub tz: rizzdb_core::TimeZone,
    /// Schema `search_path` setting.
    pub search_path: String,
    /// `extra_float_digits` setting.
    pub extra_float_digits: String,
    /// `client_min_messages` setting.
    pub client_min_messages: String,
    /// `bytea_output` setting.
    pub bytea_output: String,
    /// `default_transaction_read_only` setting.
    pub default_transaction_read_only: bool,
    /// Current transaction `transaction_read_only` setting.
    pub transaction_read_only: bool,
    /// Effective per-statement lock wait timeout (`None` disables the limit).
    pub lock_timeout: Option<Duration>,
    /// Effective per-statement execution timeout (`None` disables the limit).
    pub statement_timeout: Option<Duration>,
}

impl Default for GucValues {
    fn default() -> Self {
        Self {
            application_name: String::new(),
            client_encoding: "UTF8".to_owned(),
            date_style: "ISO, MDY".to_owned(),
            interval_style: "postgres".to_owned(),
            time_zone: "UTC".to_owned(),
            tz: rizzdb_core::TimeZone::Utc,
            search_path: "\"$user\", public".to_owned(),
            extra_float_digits: "1".to_owned(),
            client_min_messages: "notice".to_owned(),
            bytea_output: "hex".to_owned(),
            default_transaction_read_only: false,
            transaction_read_only: false,
            lock_timeout: None,
            statement_timeout: None,
        }
    }
}

/// Transactional GUC assignment action (`docs/internals/mvcc-and-transactions.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GucAction {
    /// Session-scoped `SET` / `RESET` (survives transaction commit, reverts on rollback).
    Set,
    /// Transaction-local `SET LOCAL` (reverts at end of current transaction block).
    Local,
    /// Save-scoped internal assignment (always reverts when its nest level exits).
    Save,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum GucKey {
    ApplicationName,
    ClientEncoding,
    DateStyle,
    IntervalStyle,
    TimeZone,
    SearchPath,
    ExtraFloatDigits,
    ClientMinMessages,
    ByteaOutput,
    DefaultTransactionReadOnly,
    TransactionReadOnly,
    LockTimeout,
    StatementTimeout,
}

/// Declarative PostgreSQL GUC metadata (`guc.h` / `guc_parameters.dat`).
#[derive(Clone, Copy, Debug)]
struct GucMeta {
    report_name: Option<&'static str>,
    /// Matches PostgreSQL `GUC_NO_RESET`: `RESET <param>` and `SET <param> = DEFAULT` fail with `0A000`.
    no_reset: bool,
    /// Matches PostgreSQL `GUC_NO_RESET_ALL`: `RESET ALL` / `DISCARD ALL` skip this parameter.
    no_reset_all: bool,
}

impl GucKey {
    const ALL: [Self; 13] = [
        Self::ApplicationName,
        Self::ClientEncoding,
        Self::DateStyle,
        Self::IntervalStyle,
        Self::TimeZone,
        Self::SearchPath,
        Self::ExtraFloatDigits,
        Self::ClientMinMessages,
        Self::ByteaOutput,
        Self::DefaultTransactionReadOnly,
        Self::TransactionReadOnly,
        Self::LockTimeout,
        Self::StatementTimeout,
    ];

    const fn meta(self) -> GucMeta {
        match self {
            Self::ApplicationName => GucMeta {
                report_name: Some("application_name"),
                no_reset: false,
                no_reset_all: false,
            },
            Self::ClientEncoding => GucMeta {
                report_name: Some("client_encoding"),
                no_reset: false,
                no_reset_all: false,
            },
            Self::DateStyle => GucMeta {
                report_name: Some("DateStyle"),
                no_reset: false,
                no_reset_all: false,
            },
            Self::IntervalStyle => GucMeta {
                report_name: Some("IntervalStyle"),
                no_reset: false,
                no_reset_all: false,
            },
            Self::TimeZone => GucMeta {
                report_name: Some("TimeZone"),
                no_reset: false,
                no_reset_all: false,
            },
            Self::TransactionReadOnly => GucMeta {
                report_name: None,
                no_reset: true,
                no_reset_all: true,
            },
            Self::SearchPath
            | Self::ExtraFloatDigits
            | Self::ClientMinMessages
            | Self::ByteaOutput
            | Self::DefaultTransactionReadOnly
            | Self::LockTimeout
            | Self::StatementTimeout => GucMeta {
                report_name: None,
                no_reset: false,
                no_reset_all: false,
            },
        }
    }

    const fn report_name(self) -> Option<&'static str> {
        self.meta().report_name
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum GucValue {
    Str(String),
    TimeZone(rizzdb_core::TimeZone),
    Bool(bool),
    Timeout(Option<Duration>),
}

/// PostgreSQL 4-state `GucStack` entry state (`guc.c:2042-2285`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GucStackState {
    Save,
    Local,
    Set,
    SetLocal,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct GucStackEntry<V> {
    pub(crate) nest_level: usize,
    pub(crate) state: GucStackState,
    pub(crate) prior: V,
    pub(crate) masked: Option<V>,
}

impl<V> GucStackEntry<V> {
    /// Creates a new top-of-stack entry for `action` at `nest_level`.
    #[inline]
    pub(crate) fn new(nest_level: usize, action: GucAction, prior: V) -> Self {
        let state = match action {
            GucAction::Set => GucStackState::Set,
            GucAction::Local => GucStackState::Local,
            GucAction::Save => GucStackState::Save,
        };
        Self {
            nest_level,
            state,
            prior,
            masked: None,
        }
    }

    /// Updates an existing entry already at the current `nest_level` (`push_old_value`).
    #[inline]
    pub(crate) fn update_same_level(&mut self, action: GucAction, cur_val: V) {
        match action {
            GucAction::Set => {
                self.masked = None;
                self.state = GucStackState::Set;
            }
            GucAction::Local => {
                if self.state == GucStackState::Set {
                    self.masked = Some(cur_val);
                    self.state = GucStackState::SetLocal;
                }
            }
            GucAction::Save => {
                debug_assert_eq!(self.state, GucStackState::Save);
            }
        }
    }

    /// Commits a nested entry (`top.nest_level > 1`) into its immediate parent entry at
    /// `top.nest_level - 1` (`AtEOXact_GUC` promotion merge).
    #[inline]
    pub(crate) fn merge_from_child(&mut self, child: Self) {
        match child.state {
            GucStackState::Save => unreachable!("Save handled before promotion"),
            GucStackState::Set => {
                self.masked = None;
                self.state = GucStackState::Set;
            }
            GucStackState::Local => {
                if self.state == GucStackState::Set {
                    self.masked = Some(child.prior);
                    self.state = GucStackState::SetLocal;
                }
            }
            GucStackState::SetLocal => {
                self.masked = child.masked;
                self.state = GucStackState::SetLocal;
            }
        }
    }

    /// Resolves a top-level (`nest_level == 1`) commit or any abort/save unwind into the value
    /// to restore (or `None` if the current value survives).
    #[inline]
    pub(crate) fn resolve_terminal(self, is_commit: bool) -> Option<V> {
        if !is_commit || self.state == GucStackState::Save {
            Some(self.prior)
        } else {
            match self.state {
                GucStackState::SetLocal => self.masked,
                GucStackState::Set => None,
                GucStackState::Local | GucStackState::Save => Some(self.prior),
            }
        }
    }
}

/// Per-GUC 4-state transactional savepoint stack (`docs/internals/mvcc-and-transactions.md`).
#[derive(Clone, Debug)]
pub(crate) struct GucStack<V> {
    entries: Vec<GucStackEntry<V>>,
}

impl<V> Default for GucStack<V> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
        }
    }
}

impl<V> GucStack<V> {
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// PostgreSQL `push_old_value` (`guc.c:2042-2116`): records `cur_val` before an assignment at
    /// `nest_level > 0`.
    pub(crate) fn push_old(&mut self, nest_level: usize, action: GucAction, cur_val: V) {
        if nest_level == 0 {
            return;
        }
        if let Some(top) = self.entries.last_mut()
            && top.nest_level >= nest_level
        {
            debug_assert_eq!(top.nest_level, nest_level);
            top.update_same_level(action, cur_val);
            return;
        }
        self.entries
            .push(GucStackEntry::new(nest_level, action, cur_val));
    }

    /// PostgreSQL `AtEOXact_GUC` single-level pop/promote step (`guc.c:2170-2360`), returning the
    /// final value to restore (if any) after unwinding all entries at `nest_level >= target_level`.
    pub(crate) fn unwind_step(&mut self, is_commit: bool, target_level: usize) -> Option<V> {
        let mut restored: Option<V> = None;
        while let Some(top) = self.entries.pop() {
            if top.nest_level < target_level {
                self.entries.push(top);
                break;
            }
            let step_restore =
                if !is_commit || top.state == GucStackState::Save || top.nest_level == 1 {
                    top.resolve_terminal(is_commit)
                } else {
                    let prev_level = self.entries.last().map_or(0, |e| e.nest_level);
                    if prev_level < top.nest_level - 1 {
                        let mut lowered = top;
                        lowered.nest_level -= 1;
                        self.entries.push(lowered);
                        break;
                    }
                    let prev = self
                        .entries
                        .last_mut()
                        .expect("prev_level >= top.nest_level - 1 implies non-empty");
                    prev.merge_from_child(top);
                    None
                };
            if let Some(val) = step_restore {
                restored = Some(val);
            }
        }
        restored
    }
}

/// Per-session PostgreSQL configuration parameters (GUCs), preserving startup `reset_val`s and
/// a per-GUC 4-state transactional `GucStack` for `SET`, `SET LOCAL`, `RESET`, `RESET ALL`,
/// `SAVEPOINT`, `RELEASE SAVEPOINT`, `ROLLBACK TO SAVEPOINT`, `COMMIT`, and `ROLLBACK`.
#[derive(Clone, Debug, Default)]
pub struct SessionGucs {
    cur: GucValues,
    defaults: GucValues,
    nest_level: usize,
    stacks: rizzdb_core::FxMap<GucKey, GucStack<GucValue>>,
    pending_reports: Vec<(&'static str, String)>,
    principal_read_only: bool,
}

impl SessionGucs {
    /// Builds session GUCs from startup key-value parameters, ignoring unknown/unsupported keys
    /// during startup handshake while capturing accepted values as reset defaults.
    #[must_use]
    pub fn from_startup(params: &[(String, String)]) -> Self {
        let mut gucs = Self::default();
        for (k, v) in params {
            let _ = gucs.set_param(k, Some(v));
        }
        gucs.defaults = gucs.cur.clone();
        gucs.pending_reports.clear();
        gucs
    }

    /// Builds session GUCs from PostgreSQL startup parameters, failing if the client explicitly
    /// requests an unrecognized `TimeZone`, non-UTF8 `client_encoding`, or invalid strict GUC
    /// (directly or via `options=-c ...`), and failing with [`Error::InvalidEncoding`] if any
    /// parameter contains an embedded NUL byte.
    pub fn try_from_startup(params: &[(String, String)]) -> Result<Self> {
        Self::try_from_startup_with_timeout(params, None)
    }

    /// Like [`Self::try_from_startup`], pre-seeding `statement_timeout` with `default_timeout`
    /// before applying client startup parameters and `options=-c ...` overrides.
    pub fn try_from_startup_with_timeout(
        params: &[(String, String)],
        default_timeout: Option<Duration>,
    ) -> Result<Self> {
        Self::try_from_startup_with_policy(params, default_timeout, false)
    }

    /// Like [`Self::try_from_startup_with_timeout`], latching an immutable engine-enforced
    /// read-only principal (`principal_read_only = true`) before evaluating client startup
    /// overrides so attempts to pass `-c default_transaction_read_only=off` or
    /// `-c transaction_read_only=off` fail closed with SQLSTATE `42501` (`ADR-0105`).
    pub fn try_from_startup_with_policy(
        params: &[(String, String)],
        default_timeout: Option<Duration>,
        principal_read_only: bool,
    ) -> Result<Self> {
        let mut gucs = Self::default()
            .with_default_statement_timeout(default_timeout)
            .with_principal_read_only(principal_read_only);
        for (k, v) in params {
            if k.as_bytes().contains(&0) || v.as_bytes().contains(&0) {
                return Err(Error::InvalidEncoding {
                    message: "invalid byte sequence for encoding \"UTF8\": 0x00".to_owned(),
                });
            }
            if Self::is_strict_startup_param(k) {
                gucs.set_param(k, Some(v))?;
            } else if k.eq_ignore_ascii_case("options") {
                for (opt_k, opt_v) in parse_pg_startup_options(v) {
                    if opt_k.eq_ignore_ascii_case("timezone")
                        || opt_k.eq_ignore_ascii_case("time_zone")
                        || opt_k.eq_ignore_ascii_case("time zone")
                    {
                        gucs.set_param("timezone", Some(&opt_v))?;
                    } else if opt_k.eq_ignore_ascii_case("client_encoding")
                        || opt_k.eq_ignore_ascii_case("names")
                    {
                        gucs.set_param("client_encoding", Some(&opt_v))?;
                    } else if Self::is_strict_startup_param(&opt_k) {
                        gucs.set_param(&opt_k, Some(&opt_v))?;
                    } else {
                        let _ = gucs.set_param(&opt_k, Some(&opt_v));
                    }
                }
            } else {
                let _ = gucs.set_param(k, Some(v));
            }
        }
        gucs.defaults = gucs.cur.clone();
        if principal_read_only {
            gucs.defaults.default_transaction_read_only = true;
            gucs.defaults.transaction_read_only = true;
            gucs.cur.default_transaction_read_only = true;
            gucs.cur.transaction_read_only = true;
        }
        Ok(gucs)
    }

    fn is_strict_startup_param(k: &str) -> bool {
        k.eq_ignore_ascii_case("timezone")
            || k.eq_ignore_ascii_case("time_zone")
            || k.eq_ignore_ascii_case("time zone")
            || k.eq_ignore_ascii_case("client_encoding")
            || k.eq_ignore_ascii_case("names")
            || k.eq_ignore_ascii_case("default_transaction_isolation")
            || k.eq_ignore_ascii_case("transaction_isolation")
            || k.eq_ignore_ascii_case("default_transaction_read_only")
            || k.eq_ignore_ascii_case("transaction_read_only")
    }

    /// Returns whether `raw` denotes UTC (`UTC`, `Etc/UTC`, `GMT`, `Etc/GMT`, `GMT0`, `GMT+0`,
    /// `GMT-0`, `Z`, `0`, `+00:00`, `-00:00`, `LOCAL`, `DEFAULT`, etc.).
    #[must_use]
    pub fn is_utc_timezone(raw: &str) -> bool {
        let s = raw.trim();
        let lower = s.to_ascii_lowercase();
        matches!(
            lower.as_str(),
            "utc"
                | "etc/utc"
                | "uct"
                | "etc/uct"
                | "gmt"
                | "etc/gmt"
                | "gmt0"
                | "gmt+0"
                | "gmt-0"
                | "etc/gmt0"
                | "etc/gmt+0"
                | "etc/gmt-0"
                | "universal"
                | "etc/universal"
                | "greenwich"
                | "etc/greenwich"
                | "z"
                | "0"
                | "+0"
                | "-0"
                | "+00"
                | "-00"
                | "00:00"
                | "+00:00"
                | "-00:00"
                | "+0000"
                | "-0000"
                | "00:00:00"
                | "+00:00:00"
                | "-00:00:00"
                | "local"
                | "default"
        )
    }

    /// Current GUC values.
    #[must_use]
    pub fn cur(&self) -> &GucValues {
        &self.cur
    }

    /// Configures the initial and reset default for `statement_timeout` (e.g., from
    /// `DatabaseConfig::statement_timeout` or `ServerConfig::statement_timeout`).
    #[must_use]
    pub fn with_default_statement_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.cur.statement_timeout = timeout;
        self.defaults.statement_timeout = timeout;
        self
    }

    /// Latches whether this session authenticated as an immutable read-only principal.
    #[must_use]
    pub fn with_principal_read_only(mut self, principal_read_only: bool) -> Self {
        self.principal_read_only = principal_read_only;
        if principal_read_only {
            self.cur.default_transaction_read_only = true;
            self.cur.transaction_read_only = true;
            self.defaults.default_transaction_read_only = true;
            self.defaults.transaction_read_only = true;
        }
        self
    }

    /// Whether this session is permanently bound to a read-only principal (`ADR-0105`).
    #[must_use]
    pub fn is_principal_read_only(&self) -> bool {
        self.principal_read_only
    }

    /// Effective `lock_timeout` GUC.
    #[must_use]
    pub fn lock_timeout(&self) -> Option<Duration> {
        self.cur.lock_timeout
    }

    /// Effective `statement_timeout` GUC.
    #[must_use]
    pub fn statement_timeout(&self) -> Option<Duration> {
        self.cur.statement_timeout
    }

    /// Effective raw `search_path` GUC string.
    #[must_use]
    pub fn search_path(&self) -> &str {
        &self.cur.search_path
    }

    /// Effective parsed session [`rizzdb_core::TimeZone`] (`docs/internals/sql-and-types.md`).
    #[must_use]
    pub fn time_zone(&self) -> &rizzdb_core::TimeZone {
        &self.cur.tz
    }

    /// Effective `default_transaction_read_only` GUC.
    #[must_use]
    pub fn default_transaction_read_only(&self) -> bool {
        self.principal_read_only || self.cur.default_transaction_read_only
    }

    /// Effective `transaction_read_only` GUC (current transaction's setting when inside a
    /// transaction block, otherwise `default_transaction_read_only`).
    #[must_use]
    pub fn effective_transaction_read_only(&self) -> bool {
        self.principal_read_only
            || if self.nest_level > 0 {
                self.cur.transaction_read_only
            } else {
                self.cur.default_transaction_read_only
            }
    }

    /// Parses a PostgreSQL boolean GUC value (`on`/`off`/`true`/`false`/`1`/`0`/`yes`/`no`/`t`/`f`).
    pub fn parse_bool_guc(param: &str, raw: &str) -> Result<bool> {
        let norm = raw.trim().trim_matches('\'').to_ascii_lowercase();
        match norm.as_str() {
            "on" | "true" | "1" | "yes" | "t" => Ok(true),
            "off" | "false" | "0" | "no" | "f" => Ok(false),
            _ => Err(Error::InvalidParameterValue {
                message: format!("invalid value for parameter \"{param}\": {raw:?}"),
            }),
        }
    }

    /// Updates a supported session GUC (`value == None` resets to startup default). Returns
    fn get_val(&self, key: GucKey) -> GucValue {
        match key {
            GucKey::ApplicationName => GucValue::Str(self.cur.application_name.clone()),
            GucKey::ClientEncoding => GucValue::Str(self.cur.client_encoding.clone()),
            GucKey::DateStyle => GucValue::Str(self.cur.date_style.clone()),
            GucKey::IntervalStyle => GucValue::Str(self.cur.interval_style.clone()),
            GucKey::TimeZone => GucValue::TimeZone(self.cur.tz.clone()),
            GucKey::SearchPath => GucValue::Str(self.cur.search_path.clone()),
            GucKey::ExtraFloatDigits => GucValue::Str(self.cur.extra_float_digits.clone()),
            GucKey::ClientMinMessages => GucValue::Str(self.cur.client_min_messages.clone()),
            GucKey::ByteaOutput => GucValue::Str(self.cur.bytea_output.clone()),
            GucKey::DefaultTransactionReadOnly => {
                GucValue::Bool(self.cur.default_transaction_read_only)
            }
            GucKey::TransactionReadOnly => GucValue::Bool(self.cur.transaction_read_only),
            GucKey::LockTimeout => GucValue::Timeout(self.cur.lock_timeout),
            GucKey::StatementTimeout => GucValue::Timeout(self.cur.statement_timeout),
        }
    }

    fn default_val(&self, key: GucKey) -> GucValue {
        match key {
            GucKey::ApplicationName => GucValue::Str(self.defaults.application_name.clone()),
            GucKey::ClientEncoding => GucValue::Str(self.defaults.client_encoding.clone()),
            GucKey::DateStyle => GucValue::Str(self.defaults.date_style.clone()),
            GucKey::IntervalStyle => GucValue::Str(self.defaults.interval_style.clone()),
            GucKey::TimeZone => GucValue::TimeZone(self.defaults.tz.clone()),
            GucKey::SearchPath => GucValue::Str(self.defaults.search_path.clone()),
            GucKey::ExtraFloatDigits => GucValue::Str(self.defaults.extra_float_digits.clone()),
            GucKey::ClientMinMessages => GucValue::Str(self.defaults.client_min_messages.clone()),
            GucKey::ByteaOutput => GucValue::Str(self.defaults.bytea_output.clone()),
            GucKey::DefaultTransactionReadOnly => {
                GucValue::Bool(self.defaults.default_transaction_read_only)
            }
            GucKey::TransactionReadOnly => GucValue::Bool(self.defaults.transaction_read_only),
            GucKey::LockTimeout => GucValue::Timeout(self.defaults.lock_timeout),
            GucKey::StatementTimeout => GucValue::Timeout(self.defaults.statement_timeout),
        }
    }

    /// Applies `val` to `self.cur`, returning `Some((report_name, str_val))` if `key` is a
    /// `GUC_REPORT` parameter whose effective value changed.
    fn apply_val(&mut self, key: GucKey, val: GucValue) -> Option<(&'static str, String)> {
        let changed = self.get_val(key) != val;
        match (key, val) {
            (GucKey::ApplicationName, GucValue::Str(s)) => self.cur.application_name = s,
            (GucKey::ClientEncoding, GucValue::Str(s)) => self.cur.client_encoding = s,
            (GucKey::DateStyle, GucValue::Str(s)) => self.cur.date_style = s,
            (GucKey::IntervalStyle, GucValue::Str(s)) => self.cur.interval_style = s,
            (GucKey::TimeZone, GucValue::TimeZone(tz)) => {
                self.cur.time_zone = tz.name().to_owned();
                self.cur.tz = tz;
            }
            (GucKey::SearchPath, GucValue::Str(s)) => self.cur.search_path = s,
            (GucKey::ExtraFloatDigits, GucValue::Str(s)) => self.cur.extra_float_digits = s,
            (GucKey::ClientMinMessages, GucValue::Str(s)) => self.cur.client_min_messages = s,
            (GucKey::ByteaOutput, GucValue::Str(s)) => self.cur.bytea_output = s,
            (GucKey::DefaultTransactionReadOnly, GucValue::Bool(b)) => {
                self.cur.default_transaction_read_only = b;
            }
            (GucKey::TransactionReadOnly, GucValue::Bool(b)) => {
                self.cur.transaction_read_only = b;
            }
            (GucKey::LockTimeout, GucValue::Timeout(t)) => self.cur.lock_timeout = t,
            (GucKey::StatementTimeout, GucValue::Timeout(t)) => self.cur.statement_timeout = t,
            _ => unreachable!("GucKey/GucValue type mismatch"),
        }
        if changed && let Some(name) = key.report_name() {
            match self.get_val(key) {
                GucValue::Str(s) => return Some((name, s)),
                GucValue::TimeZone(tz) => return Some((name, tz.name().to_owned())),
                GucValue::Bool(_) | GucValue::Timeout(_) => {}
            }
        }
        None
    }

    /// PostgreSQL `push_old_value` (`guc.c:2042-2116`): records the prior value before an
    /// assignment at the current transactional nesting level (`nest_level > 0`).
    fn push_old_value(&mut self, key: GucKey, action: GucAction) {
        if self.nest_level == 0 {
            return;
        }
        let cur_val = self.get_val(key);
        self.stacks
            .entry(key)
            .or_default()
            .push_old(self.nest_level, action, cur_val);
    }

    /// Enters top-level transaction GUC nesting (`GUCNestLevel = 1`, PG `AtStart_GUC`),
    /// inheriting `default_transaction_read_only` for `transaction_read_only`.
    pub fn at_start_txn(&mut self) {
        self.at_start_txn_with_read_only(self.cur.default_transaction_read_only);
    }

    /// Enters top-level transaction GUC nesting (`GUCNestLevel = 1`) with an explicit
    /// `transaction_read_only` mode (`BEGIN READ ONLY` / `BEGIN READ WRITE`).
    pub fn at_start_txn_with_read_only(&mut self, read_only: bool) {
        if self.nest_level == 0 {
            self.nest_level = 1;
            self.push_old_value(GucKey::TransactionReadOnly, GucAction::Local);
            let _ = self.apply_val(GucKey::TransactionReadOnly, GucValue::Bool(read_only));
        }
    }

    /// Enters a new subtransaction / savepoint GUC nesting level (`PG NewGUCNestLevel`).
    pub fn new_nest_level(&mut self) -> usize {
        self.nest_level += 1;
        self.nest_level
    }

    /// Current GUC nesting level (`0` outside a transaction block, `1` at top txn, `>= 2` inside
    /// savepoints).
    #[must_use]
    pub fn nest_level(&self) -> usize {
        self.nest_level
    }

    /// Drains any pending `GUC_REPORT` `ParameterStatus` updates accumulated by transactional
    /// rollbacks, error-aborts, or `SET LOCAL` commits (`ReportChangedGUCOptions`).
    pub fn take_param_statuses(&mut self) -> Vec<(&'static str, String)> {
        std::mem::take(&mut self.pending_reports)
    }

    /// PostgreSQL `AtEOXact_GUC` (`guc.c:2170-2360`): commits or aborts all GUC stack frames at
    /// `nest_level >= target_level`, returning and recording any `GUC_REPORT` updates.
    pub fn at_eoxact(
        &mut self,
        is_commit: bool,
        target_level: usize,
    ) -> Vec<(&'static str, String)> {
        if target_level == 0 || self.nest_level < target_level {
            return Vec::new();
        }
        let mut updates = Vec::new();
        if is_commit {
            for level in (target_level..=self.nest_level).rev() {
                self.at_eoxact_step(true, level, &mut updates);
            }
        } else {
            self.at_eoxact_step(false, target_level, &mut updates);
        }
        self.nest_level = target_level - 1;
        self.pending_reports.extend(updates.iter().cloned());
        updates
    }

    fn at_eoxact_step(
        &mut self,
        is_commit: bool,
        target_level: usize,
        updates: &mut Vec<(&'static str, String)>,
    ) {
        for key in GucKey::ALL {
            let restore = self
                .stacks
                .get_mut(&key)
                .and_then(|stack| stack.unwind_step(is_commit, target_level));
            if let Some(val) = restore
                && let Some(upd) = self.apply_val(key, val)
            {
                updates.push(upd);
            }
            if self.stacks.get(&key).is_some_and(GucStack::is_empty) {
                self.stacks.remove(&key);
            }
        }
    }

    /// Applies `SET <param> = <value>` (`value = Some(...)`) or `RESET <param>` / `SET <param> =
    /// DEFAULT` (`value = None`) with session-scoped [`GucAction::Set`].
    pub fn set_param(
        &mut self,
        raw_param: &str,
        value: Option<&str>,
    ) -> Result<Option<(&'static str, String)>> {
        self.set_param_with_action(raw_param, value, GucAction::Set)
    }

    /// Applies `SET [LOCAL] <param> = <value>` or `RESET <param>` with explicit [`GucAction`],
    /// validating before mutating the transactional `GucStack` and returning
    /// `Some((report_name, new_value))` when PostgreSQL `GUC_REPORT` requires a `ParameterStatus`.
    pub fn set_param_with_action(
        &mut self,
        raw_param: &str,
        value: Option<&str>,
        action: GucAction,
    ) -> Result<Option<(&'static str, String)>> {
        if raw_param.as_bytes().contains(&0) || value.is_some_and(|v| v.as_bytes().contains(&0)) {
            return Err(Error::InvalidEncoding {
                message: "invalid byte sequence for encoding \"UTF8\": 0x00".to_owned(),
            });
        }
        if let Some(v) = value
            && v.len() > MAX_GUC_VALUE_BYTES
        {
            return Err(Error::InvalidValue {
                message: format!(
                    "configuration parameter {raw_param:?} value exceeds maximum length ({MAX_GUC_VALUE_BYTES} bytes)"
                ),
            });
        }
        let key_lower = raw_param.to_ascii_lowercase();
        if key_lower.as_str() == "standard_conforming_strings" {
            let is_on = value.is_none_or(|v| {
                v.eq_ignore_ascii_case("on") || v.eq_ignore_ascii_case("true") || v == "1"
            });
            if !is_on {
                return Err(Error::Unsupported {
                    message: "standard_conforming_strings cannot be disabled in RizzDB".to_owned(),
                });
            }
            return Ok(Some(("standard_conforming_strings", "on".to_owned())));
        }

        let (guc_key, new_val, report_always) = match key_lower.as_str() {
            "application_name" => {
                let next = value
                    .map(str::to_owned)
                    .unwrap_or_else(|| self.defaults.application_name.clone());
                (GucKey::ApplicationName, GucValue::Str(next), true)
            }
            "client_encoding" | "names" => {
                let next = match value {
                    None => self.defaults.client_encoding.clone(),
                    Some(v)
                        if v.eq_ignore_ascii_case("UTF8")
                            || v.eq_ignore_ascii_case("UTF-8")
                            || v.eq_ignore_ascii_case("UNICODE") =>
                    {
                        "UTF8".to_owned()
                    }
                    Some(other) => {
                        return Err(Error::Unsupported {
                            message: format!(
                                "unsupported client_encoding {other:?} (only UTF8 is supported)"
                            ),
                        });
                    }
                };
                (GucKey::ClientEncoding, GucValue::Str(next), true)
            }
            "datestyle" => {
                let next = value
                    .map(str::to_owned)
                    .unwrap_or_else(|| self.defaults.date_style.clone());
                (GucKey::DateStyle, GucValue::Str(next), true)
            }
            "intervalstyle" => {
                let next = value
                    .map(str::to_owned)
                    .unwrap_or_else(|| self.defaults.interval_style.clone());
                (GucKey::IntervalStyle, GucValue::Str(next), true)
            }
            "timezone" | "time zone" => {
                let next = match value {
                    None => self.defaults.tz.clone(),
                    Some(v)
                        if v.trim().eq_ignore_ascii_case("LOCAL")
                            || v.trim().eq_ignore_ascii_case("DEFAULT") =>
                    {
                        self.defaults.tz.clone()
                    }
                    Some(v) => rizzdb_core::TimeZone::parse(v)?,
                };
                (GucKey::TimeZone, GucValue::TimeZone(next), true)
            }
            "search_path" => {
                let next = value
                    .map(str::to_owned)
                    .unwrap_or_else(|| self.defaults.search_path.clone());
                (GucKey::SearchPath, GucValue::Str(next), false)
            }
            "extra_float_digits" => {
                let next = value
                    .map(str::to_owned)
                    .unwrap_or_else(|| self.defaults.extra_float_digits.clone());
                (GucKey::ExtraFloatDigits, GucValue::Str(next), false)
            }
            "client_min_messages" => {
                let next = value
                    .map(str::to_ascii_lowercase)
                    .unwrap_or_else(|| self.defaults.client_min_messages.clone());
                (GucKey::ClientMinMessages, GucValue::Str(next), false)
            }
            "bytea_output" => {
                let next = value
                    .map(str::to_ascii_lowercase)
                    .unwrap_or_else(|| self.defaults.bytea_output.clone());
                (GucKey::ByteaOutput, GucValue::Str(next), false)
            }
            "lock_timeout" => {
                let next = match value {
                    None => self.defaults.lock_timeout,
                    Some(v) => Self::parse_timeout("lock_timeout", v)?,
                };
                (GucKey::LockTimeout, GucValue::Timeout(next), false)
            }
            "statement_timeout" => {
                let next = match value {
                    None => self.defaults.statement_timeout,
                    Some(v) => Self::parse_timeout("statement_timeout", v)?,
                };
                (GucKey::StatementTimeout, GucValue::Timeout(next), false)
            }
            "default_transaction_isolation" | "transaction_isolation" => {
                if let Some(v) = value {
                    let norm = v
                        .trim()
                        .trim_matches('\'')
                        .trim_matches('"')
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                        .to_ascii_lowercase();
                    if norm != "repeatable read" && norm != "default" {
                        return Err(Error::Unsupported {
                            message: format!(
                                "isolation level {v:?} is not supported (only REPEATABLE READ is supported)"
                            ),
                        });
                    }
                }
                return Ok(None);
            }
            "default_transaction_read_only" => {
                let next = match value {
                    None => self.defaults.default_transaction_read_only,
                    Some(v) if v.trim().trim_matches('\'').eq_ignore_ascii_case("default") => {
                        self.defaults.default_transaction_read_only
                    }
                    Some(v) => Self::parse_bool_guc("default_transaction_read_only", v)?,
                };
                if self.principal_read_only && !next {
                    return Err(Error::PermissionDenied {
                        message: "cannot disable default_transaction_read_only for read-only user"
                            .to_owned(),
                    });
                }
                (
                    GucKey::DefaultTransactionReadOnly,
                    GucValue::Bool(next),
                    false,
                )
            }
            "transaction_read_only" => {
                let next = match value {
                    None => {
                        return Err(Error::Unsupported {
                            message: "parameter \"transaction_read_only\" cannot be reset"
                                .to_owned(),
                        });
                    }
                    Some(v) if v.trim().trim_matches('\'').eq_ignore_ascii_case("default") => {
                        return Err(Error::Unsupported {
                            message: "parameter \"transaction_read_only\" cannot be reset"
                                .to_owned(),
                        });
                    }
                    Some(v) => Self::parse_bool_guc("transaction_read_only", v)?,
                };
                if self.principal_read_only && !next {
                    return Err(Error::PermissionDenied {
                        message: "cannot set transaction read-write mode for read-only user"
                            .to_owned(),
                    });
                }
                (GucKey::TransactionReadOnly, GucValue::Bool(next), false)
            }
            _ => {
                return Err(Error::Unsupported {
                    message: format!("unsupported SET/RESET parameter {raw_param:?}"),
                });
            }
        };

        if value.is_none() && guc_key.meta().no_reset {
            return Err(Error::Unsupported {
                message: format!("parameter \"{raw_param}\" cannot be reset"),
            });
        }

        self.push_old_value(guc_key, action);
        let report_str = match &new_val {
            GucValue::Str(s) if report_always => guc_key.report_name().map(|n| (n, s.clone())),
            GucValue::TimeZone(tz) if report_always => {
                guc_key.report_name().map(|n| (n, tz.name().to_owned()))
            }
            GucValue::Str(_) | GucValue::TimeZone(_) | GucValue::Bool(_) | GucValue::Timeout(_) => {
                None
            }
        };
        let _ = self.apply_val(guc_key, new_val);
        Ok(report_str)
    }

    fn parse_timeout(param: &str, raw: &str) -> Result<Option<Duration>> {
        let s = raw.trim();
        let lower = s.to_ascii_lowercase();
        let (num_str, mult_ms): (&str, u64) = if let Some(p) = lower.strip_suffix("ms") {
            (p.trim(), 1)
        } else if let Some(p) = lower.strip_suffix("min") {
            (p.trim(), 60_000)
        } else if let Some(p) = lower.strip_suffix('s') {
            (p.trim(), 1_000)
        } else if let Some(p) = lower.strip_suffix('h') {
            (p.trim(), 3_600_000)
        } else {
            (lower.as_str(), 1)
        };
        let n: u64 = num_str.parse().map_err(|_| Error::InvalidParameterValue {
            message: format!("invalid value for parameter \"{param}\": {raw:?}"),
        })?;
        if n == 0 {
            Ok(None)
        } else {
            Ok(Some(Duration::from_millis(n.saturating_mul(mult_ms))))
        }
    }

    /// Transactionally resets all resettable GUCs to their startup defaults (`RESET ALL`),
    /// skipping parameters marked `GUC_NO_RESET_ALL` (such as `transaction_read_only`), and
    /// returns `GUC_REPORT` updates for parameters whose effective value changed.
    pub fn reset_all(&mut self) -> Vec<(&'static str, String)> {
        let mut updates = Vec::new();
        for key in GucKey::ALL {
            if key.meta().no_reset_all {
                continue;
            }
            self.push_old_value(key, GucAction::Set);
            let def_val = self.default_val(key);
            if let Some(upd) = self.apply_val(key, def_val) {
                updates.push(upd);
            }
        }
        updates
    }

    fn format_timeout(timeout: Option<Duration>) -> String {
        match timeout {
            None => "0".to_owned(),
            Some(d) => {
                let ms = d.as_millis();
                if ms == 0 {
                    "0".to_owned()
                } else if ms.is_multiple_of(1000) {
                    format!("{}s", ms / 1000)
                } else {
                    format!("{ms}ms")
                }
            }
        }
    }

    /// Returns the formatted string value for `SHOW <what>`.
    pub fn show_param(&self, what: &str) -> Result<String> {
        let key = what.to_ascii_lowercase();
        let val = match key.as_str() {
            "server_version" => "19.0 (RizzDB)".to_owned(),
            "server_version_num" => "190000".to_owned(),
            "transaction_isolation" | "default_transaction_isolation" => {
                "repeatable read".to_owned()
            }
            "transaction_read_only" => {
                if self.effective_transaction_read_only() {
                    "on".to_owned()
                } else {
                    "off".to_owned()
                }
            }
            "default_transaction_read_only" => {
                if self.default_transaction_read_only() {
                    "on".to_owned()
                } else {
                    "off".to_owned()
                }
            }
            "server_encoding" => "UTF8".to_owned(),
            "client_encoding" => self.cur.client_encoding.clone(),
            "standard_conforming_strings" | "integer_datetimes" => "on".to_owned(),
            "datestyle" => self.cur.date_style.clone(),
            "intervalstyle" => self.cur.interval_style.clone(),
            "timezone" | "time zone" => self.cur.time_zone.clone(),
            "application_name" => self.cur.application_name.clone(),
            "search_path" => self.cur.search_path.clone(),
            "extra_float_digits" => self.cur.extra_float_digits.clone(),
            "client_min_messages" => self.cur.client_min_messages.clone(),
            "bytea_output" => self.cur.bytea_output.clone(),
            "statement_timeout" => Self::format_timeout(self.cur.statement_timeout),
            "lock_timeout" => Self::format_timeout(self.cur.lock_timeout),
            "max_identifier_length" => "63".to_owned(),
            "is_superuser" => {
                if self.principal_read_only {
                    "off".to_owned()
                } else {
                    "on".to_owned()
                }
            }
            "in_hot_standby" => "off".to_owned(),
            "default_table_access_method" => "heap".to_owned(),
            _ => {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::UndefinedObject,
                    message: format!("unrecognized configuration parameter \"{what}\""),
                });
            }
        };
        Ok(val)
    }

    /// Returns all `(name, setting, description)` entries for `SHOW ALL`.
    #[must_use]
    pub fn show_all(&self) -> Vec<(&'static str, String, &'static str)> {
        vec![
            (
                "application_name",
                self.cur.application_name.clone(),
                "Sets the application name to be reported in statistics and logs.",
            ),
            (
                "bytea_output",
                self.cur.bytea_output.clone(),
                "Sets the output format for bytea.",
            ),
            (
                "client_encoding",
                self.cur.client_encoding.clone(),
                "Sets the client's character set encoding.",
            ),
            (
                "client_min_messages",
                self.cur.client_min_messages.clone(),
                "Sets the message levels that are sent to the client.",
            ),
            (
                "DateStyle",
                self.cur.date_style.clone(),
                "Sets the display format for date and time values.",
            ),
            (
                "default_table_access_method",
                "heap".to_owned(),
                "Sets the default table access method for new tables.",
            ),
            (
                "default_transaction_isolation",
                "repeatable read".to_owned(),
                "Sets the transaction isolation level of each new transaction.",
            ),
            (
                "default_transaction_read_only",
                if self.default_transaction_read_only() {
                    "on".to_owned()
                } else {
                    "off".to_owned()
                },
                "Sets the default read-only status of new transactions.",
            ),
            (
                "extra_float_digits",
                self.cur.extra_float_digits.clone(),
                "Sets the number of digits displayed for floating-point values.",
            ),
            (
                "in_hot_standby",
                "off".to_owned(),
                "Shows whether hot standby is currently active.",
            ),
            (
                "integer_datetimes",
                "on".to_owned(),
                "Datetimes are integer based.",
            ),
            (
                "IntervalStyle",
                self.cur.interval_style.clone(),
                "Sets the display format for interval values.",
            ),
            (
                "is_superuser",
                if self.principal_read_only {
                    "off".to_owned()
                } else {
                    "on".to_owned()
                },
                "Shows whether the current user is a superuser.",
            ),
            (
                "max_identifier_length",
                "63".to_owned(),
                "Shows the maximum identifier length.",
            ),
            (
                "search_path",
                self.cur.search_path.clone(),
                "Sets the schema search order for names that are not schema-qualified.",
            ),
            (
                "server_encoding",
                "UTF8".to_owned(),
                "Sets the server (database) character set encoding.",
            ),
            (
                "server_version",
                "19.0 (RizzDB)".to_owned(),
                "Shows the server version.",
            ),
            (
                "server_version_num",
                "190000".to_owned(),
                "Shows the server version as an integer.",
            ),
            (
                "standard_conforming_strings",
                "on".to_owned(),
                "Causes '...' strings to treat backslashes literally.",
            ),
            (
                "statement_timeout",
                Self::format_timeout(self.cur.statement_timeout),
                "Sets the maximum allowed duration of any statement.",
            ),
            (
                "lock_timeout",
                Self::format_timeout(self.cur.lock_timeout),
                "Sets the maximum allowed duration of any wait for a lock.",
            ),
            (
                "TimeZone",
                self.cur.time_zone.clone(),
                "Sets the time zone for displaying and interpreting time stamps.",
            ),
            (
                "transaction_isolation",
                "repeatable read".to_owned(),
                "Sets the current transaction's isolation level.",
            ),
            (
                "transaction_read_only",
                if self.effective_transaction_read_only() {
                    "on".to_owned()
                } else {
                    "off".to_owned()
                },
                "Sets the current transaction's read-only status.",
            ),
        ]
    }
}
