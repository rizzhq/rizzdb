//! Unified SQL session state machine shared by `rizzdb-server` (pgwire) and embedded
//! `rizzdb::Connection` (PostgreSQL `TBlockState` + `FirstSnapshotSet` model; ADR-0082).
//!
//! Centralizing transaction block states (`Idle`, `Implicit`, `Explicit`, `Aborted`), savepoint
//! stack management, session GUCs, per-session sequence state (`currval`/`lastval`), and
//! ADR-0082 lock-wait retries here guarantees that embedded and wire sessions obey identical
//! snapshot-stability, savepoint, and retry invariants.

use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use rizzdb_core::{CatalogVersion, Error, Result, Timestamp, Value};
use rizzdb_txn::{Engine, OwnedTxn, TxnSavepoint};

use crate::{PreparedSql, SessionSeqState, SqlResult, Statement};

/// Maximum number of fresh-snapshot retries after a lock-wait `WriteConflict` (ADR-0082).
pub const MAX_LOCK_WAIT_RETRIES: usize = 64;

/// Maximum number of active nested savepoints in one transaction.
pub const MAX_SAVEPOINTS_PER_TXN: usize = 256;

/// Maximum length in bytes of a savepoint name.
pub const MAX_SAVEPOINT_NAME_BYTES: usize = 256;

/// Maximum length in bytes of a session GUC value.
pub const MAX_GUC_VALUE_BYTES: usize = 4096;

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
    /// Parsed active session [`rizzdb_core::TimeZone`] (`ADR-0128`).
    pub tz: rizzdb_core::TimeZone,
    /// Schema `search_path` setting.
    pub search_path: String,
    /// `extra_float_digits` setting.
    pub extra_float_digits: String,
    /// `client_min_messages` setting.
    pub client_min_messages: String,
    /// `bytea_output` setting.
    pub bytea_output: String,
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
            lock_timeout: None,
            statement_timeout: None,
        }
    }
}

/// GUC assignment action (`refs/postgres/src/backend/utils/misc/guc.c:2042-2116`).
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
    LockTimeout,
    StatementTimeout,
}

impl GucKey {
    const ALL: [Self; 11] = [
        Self::ApplicationName,
        Self::ClientEncoding,
        Self::DateStyle,
        Self::IntervalStyle,
        Self::TimeZone,
        Self::SearchPath,
        Self::ExtraFloatDigits,
        Self::ClientMinMessages,
        Self::ByteaOutput,
        Self::LockTimeout,
        Self::StatementTimeout,
    ];

    fn report_name(self) -> Option<&'static str> {
        match self {
            Self::ApplicationName => Some("application_name"),
            Self::ClientEncoding => Some("client_encoding"),
            Self::DateStyle => Some("DateStyle"),
            Self::IntervalStyle => Some("IntervalStyle"),
            Self::TimeZone => Some("TimeZone"),
            Self::SearchPath
            | Self::ExtraFloatDigits
            | Self::ClientMinMessages
            | Self::ByteaOutput
            | Self::LockTimeout
            | Self::StatementTimeout => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum GucValue {
    Str(String),
    TimeZone(rizzdb_core::TimeZone),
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

/// Per-GUC 4-state transactional savepoint stack (`refs/postgres/src/backend/utils/misc/guc.c`).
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
        let mut gucs = Self::default().with_default_statement_timeout(default_timeout);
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

    /// Effective parsed session [`rizzdb_core::TimeZone`] (`ADR-0128`).
    #[must_use]
    pub fn time_zone(&self) -> &rizzdb_core::TimeZone {
        &self.cur.tz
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
            (GucKey::LockTimeout, GucValue::Timeout(t)) => self.cur.lock_timeout = t,
            (GucKey::StatementTimeout, GucValue::Timeout(t)) => self.cur.statement_timeout = t,
            _ => unreachable!("GucKey/GucValue type mismatch"),
        }
        if changed && let Some(name) = key.report_name() {
            match self.get_val(key) {
                GucValue::Str(s) => return Some((name, s)),
                GucValue::TimeZone(tz) => return Some((name, tz.name().to_owned())),
                GucValue::Timeout(_) => {}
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

    /// Enters top-level transaction GUC nesting (`GUCNestLevel = 1`, PG `AtStart_GUC`).
    pub fn at_start_txn(&mut self) {
        if self.nest_level == 0 {
            self.nest_level = 1;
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
            "default_transaction_read_only" | "transaction_read_only" => {
                if let Some(v) = value {
                    let norm = v.trim().trim_matches('\'').to_ascii_lowercase();
                    match norm.as_str() {
                        "off" | "false" | "0" | "no" | "f" | "default" => {}
                        "on" | "true" | "1" | "yes" | "t" => {
                            return Err(Error::Unsupported {
                                message: format!(
                                    "{key_lower} = on (READ ONLY transactions) is not supported"
                                ),
                            });
                        }
                        _ => {
                            return Err(Error::InvalidParameterValue {
                                message: format!(
                                    "invalid value for parameter \"{key_lower}\": {v:?}"
                                ),
                            });
                        }
                    }
                }
                return Ok(None);
            }
            _ => {
                return Err(Error::Unsupported {
                    message: format!("unsupported SET/RESET parameter {raw_param:?}"),
                });
            }
        };

        self.push_old_value(guc_key, action);
        let report_str = match &new_val {
            GucValue::Str(s) if report_always => guc_key.report_name().map(|n| (n, s.clone())),
            GucValue::TimeZone(tz) if report_always => {
                guc_key.report_name().map(|n| (n, tz.name().to_owned()))
            }
            GucValue::Str(_) | GucValue::TimeZone(_) | GucValue::Timeout(_) => None,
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

    /// Transactionally resets all GUCs to their startup defaults (`RESET ALL`) and returns
    /// `GUC_REPORT` updates for parameters whose effective value changed.
    pub fn reset_all(&mut self) -> Vec<(&'static str, String)> {
        let mut updates = Vec::new();
        for key in GucKey::ALL {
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
            "transaction_read_only" | "default_transaction_read_only" => "off".to_owned(),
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
            "is_superuser" => "on".to_owned(),
            "in_hot_standby" => "off".to_owned(),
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
                "default_transaction_isolation",
                "repeatable read".to_owned(),
                "Sets the transaction isolation level of each new transaction.",
            ),
            (
                "default_transaction_read_only",
                "off".to_owned(),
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
                "on".to_owned(),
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
                "off".to_owned(),
                "Sets the current transaction's read-only status.",
            ),
        ]
    }
}

use crate::guc_sql::parse_pg_startup_options;

/// PostgreSQL-style transaction block state (`TBlockState` in `xact.c`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxnBlockState {
    /// Idle (`'I'`): no active transaction.
    Idle,
    /// Implicit transaction block started for a multi-statement Simple Query or an Extended Query
    /// execution before `Sync`.
    Implicit,
    /// Explicit transaction block started by `BEGIN` / `START TRANSACTION` (`'T'`).
    Explicit,
    /// Aborted explicit transaction block (`'E'`): commands rejected until `ROLLBACK`, `COMMIT`
    /// (which rolls back), or `ROLLBACK TO SAVEPOINT`.
    Aborted,
}

/// Outcome of a PostgreSQL-style `BEGIN` command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BeginOutcome {
    /// Started a fresh explicit transaction from `Idle`.
    Started,
    /// Promoted an active `Implicit` transaction to `Explicit` without warning.
    Promoted,
    /// Already in an `Explicit` transaction (PostgreSQL emits warning `25001`).
    AlreadyInTransaction,
}

/// Outcome of a PostgreSQL-style `COMMIT` command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommitOutcome {
    /// Committed the active transaction, returning its commit timestamp (`None` if read-only).
    Committed(Option<Timestamp>),
    /// Rolled back an `Aborted` transaction block (PostgreSQL returns tag `ROLLBACK`).
    RolledBackAborted,
    /// No transaction was active (`Idle`).
    NoActiveTransaction,
}

/// Unified SQL session state machine shared by `rizzdb-server` and embedded `rizzdb::Connection`.
///
/// Holds a `Weak<Engine>` so an idle session never prevents `Database::close` from releasing the
/// engine; active transactions hold an [`OwnedTxn`] which pins the engine until commit/rollback.
pub struct SqlSession {
    engine: Weak<Engine>,
    txn: Option<OwnedTxn>,
    state: TxnBlockState,
    savepoints: Vec<(String, TxnSavepoint)>,
    gucs: SessionGucs,
    seq_state: Arc<Mutex<SessionSeqState>>,
}

fn aborted_txn_error() -> Error {
    Error::InvalidQuery {
        kind: rizzdb_core::QueryErrorKind::InFailedSqlTransaction,
        message: "current transaction is aborted, commands ignored until end of transaction block"
            .to_owned(),
    }
}

impl SqlSession {
    /// Creates a new idle session attached weakly to `engine` with startup `gucs`.
    #[must_use]
    pub fn new(engine: Weak<Engine>, gucs: SessionGucs) -> Self {
        Self {
            engine,
            txn: None,
            state: TxnBlockState::Idle,
            savepoints: Vec::new(),
            gucs,
            // lock: leaf (held only to read/update per-session currval/lastval map)
            seq_state: Arc::new(Mutex::new(SessionSeqState::default())),
        }
    }

    /// Resolves the backing engine, returning [`Error::Closed`] if dropped or closed.
    pub fn engine(&self) -> Result<Arc<Engine>> {
        let engine = self.engine.upgrade().ok_or(Error::Closed)?;
        if engine.is_closed() {
            return Err(Error::Closed);
        }
        Ok(engine)
    }

    /// Current transaction block state.
    #[must_use]
    pub fn state(&self) -> TxnBlockState {
        self.state
    }

    /// Whether the session is idle (no implicit, explicit, or aborted transaction block).
    #[must_use]
    pub fn is_idle(&self) -> bool {
        self.state == TxnBlockState::Idle
    }

    /// Whether an implicit transaction is currently open.
    #[must_use]
    pub fn is_implicit(&self) -> bool {
        self.state == TxnBlockState::Implicit
    }

    /// Whether an active (non-aborted) explicit transaction is currently open.
    #[must_use]
    pub fn is_explicit_active(&self) -> bool {
        self.state == TxnBlockState::Explicit
    }

    /// Whether the session is inside an explicit transaction block (active or aborted).
    #[must_use]
    pub fn is_explicit_block(&self) -> bool {
        matches!(self.state, TxnBlockState::Explicit | TxnBlockState::Aborted)
    }

    /// Whether the session is in an aborted explicit transaction block.
    #[must_use]
    pub fn is_aborted(&self) -> bool {
        self.state == TxnBlockState::Aborted
    }

    /// Whether any transaction block (implicit, explicit, or aborted) is open.
    #[must_use]
    pub fn in_transaction(&self) -> bool {
        self.state != TxnBlockState::Idle
    }

    /// Immutable reference to the active [`OwnedTxn`], if any.
    #[must_use]
    pub fn txn(&self) -> Option<&OwnedTxn> {
        self.txn.as_ref()
    }

    /// Mutable reference to the active [`OwnedTxn`], if any.
    pub fn txn_mut(&mut self) -> Option<&mut OwnedTxn> {
        self.txn.as_mut()
    }

    /// Mutable reference to the active `Option<OwnedTxn>` slot (for wire `COPY` handlers).
    pub fn txn_slot_mut(&mut self) -> &mut Option<OwnedTxn> {
        &mut self.txn
    }

    /// Session GUCs.
    #[must_use]
    pub fn gucs(&self) -> &SessionGucs {
        &self.gucs
    }

    /// Mutable session GUCs.
    pub fn gucs_mut(&mut self) -> &mut SessionGucs {
        &mut self.gucs
    }

    /// Shared per-session `currval`/`lastval` state.
    #[must_use]
    pub fn seq_state(&self) -> &Arc<Mutex<SessionSeqState>> {
        &self.seq_state
    }

    /// Clears per-session `currval`/`lastval` sequence state (used by `DISCARD SEQUENCES`/`ALL`).
    pub fn reset_seq_state(&self) {
        if let Ok(mut seq) = self.seq_state.lock() {
            seq.by_seq.clear();
            seq.last = None;
        }
    }

    /// Current catalog version visible to this session (the active transaction's snapshot version
    /// when in a transaction, else the engine's latest committed catalog version).
    #[must_use]
    pub fn current_catalog_version(&self) -> CatalogVersion {
        if let Some(tx) = self.txn.as_ref() {
            tx.snapshot().catalog_version
        } else if let Some(engine) = self.engine.upgrade() {
            engine.catalog_version()
        } else {
            CatalogVersion::ZERO
        }
    }

    /// PostgreSQL `ReadyForQuery` status byte (`b'I'`, `b'T'`, or `b'E'`).
    #[must_use]
    pub fn ready_status(&self) -> u8 {
        debug_assert_ne!(
            self.state,
            TxnBlockState::Implicit,
            "implicit transaction must be committed or aborted before ReadyForQuery"
        );
        match self.state {
            TxnBlockState::Aborted => b'E',
            TxnBlockState::Explicit | TxnBlockState::Implicit => b'T',
            TxnBlockState::Idle => b'I',
        }
    }

    /// Rejects non-transaction-ending commands when in [`TxnBlockState::Aborted`].
    pub fn check_not_aborted(&self, is_txn_end: bool) -> Result<()> {
        if self.state == TxnBlockState::Aborted && !is_txn_end {
            return Err(aborted_txn_error());
        }
        Ok(())
    }

    /// Marks the active transaction's snapshot as used (e.g. before streaming row 0 of `SELECT` or
    /// `COPY TO STDOUT`, or on entering `COPY FROM STDIN`).
    pub fn mark_snapshot_used(&self) {
        if let Some(tx) = self.txn.as_ref() {
            tx.mark_snapshot_used();
        }
    }

    /// Starts an implicit transaction block from `Idle`.
    pub fn begin_implicit(&mut self) -> Result<()> {
        if self.state != TxnBlockState::Idle {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: "cannot begin implicit transaction while another transaction is active"
                    .to_owned(),
            });
        }
        debug_assert!(self.txn.is_none());
        let engine = self.engine()?;
        self.txn = Some(engine.session().begin()?);
        self.state = TxnBlockState::Implicit;
        self.savepoints.clear();
        self.gucs.at_start_txn();
        Ok(())
    }

    /// Ensures an implicit transaction is open when `implicit_eligible && self.is_idle()`.
    pub fn ensure_implicit(&mut self, implicit_eligible: bool) -> Result<()> {
        if implicit_eligible && self.state == TxnBlockState::Idle {
            self.begin_implicit()?;
        }
        Ok(())
    }

    /// PostgreSQL-style `BEGIN` / `START TRANSACTION`: starts from `Idle`, promotes `Implicit`
    /// without warning, or reports [`BeginOutcome::AlreadyInTransaction`] if already `Explicit`.
    pub fn begin_explicit(&mut self) -> Result<BeginOutcome> {
        self.check_not_aborted(false)?;
        match self.state {
            TxnBlockState::Explicit => Ok(BeginOutcome::AlreadyInTransaction),
            TxnBlockState::Implicit => {
                // Promote an active implicit transaction to an explicit transaction block without
                // warning, matching PostgreSQL's TBLOCK_IMPLICIT_INPROGRESS transition.
                self.state = TxnBlockState::Explicit;
                self.savepoints.clear();
                self.gucs.at_start_txn();
                Ok(BeginOutcome::Promoted)
            }
            TxnBlockState::Idle => {
                let engine = self.engine()?;
                self.txn = Some(engine.session().begin()?);
                self.state = TxnBlockState::Explicit;
                self.savepoints.clear();
                self.gucs.at_start_txn();
                Ok(BeginOutcome::Started)
            }
            TxnBlockState::Aborted => unreachable!("rejected by check_not_aborted"),
        }
    }

    /// Strict `BEGIN` for embedded Rust callers: fails if any transaction is already open.
    pub fn begin_explicit_strict(&mut self) -> Result<()> {
        if self.state != TxnBlockState::Idle {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: "a transaction is already active on this connection".to_owned(),
            });
        }
        let engine = self.engine()?;
        self.txn = Some(engine.session().begin()?);
        self.state = TxnBlockState::Explicit;
        self.savepoints.clear();
        self.gucs.at_start_txn();
        Ok(())
    }

    /// PostgreSQL-style `COMMIT`: commits `Explicit`/`Implicit`, rolls back `Aborted`, or returns
    /// [`CommitOutcome::NoActiveTransaction`] when `Idle`.
    pub fn commit_explicit(&mut self) -> Result<CommitOutcome> {
        self.savepoints.clear();
        match self.state {
            TxnBlockState::Aborted => {
                self.txn = None;
                self.state = TxnBlockState::Idle;
                let _ = self.gucs.at_eoxact(false, 1);
                Ok(CommitOutcome::RolledBackAborted)
            }
            TxnBlockState::Explicit | TxnBlockState::Implicit => {
                let tx = self.txn.take();
                self.state = TxnBlockState::Idle;
                let res = if let Some(tx) = tx {
                    tx.commit()
                } else {
                    Ok(None)
                };
                match res {
                    Ok(ts) => {
                        let _ = self.gucs.at_eoxact(true, 1);
                        Ok(CommitOutcome::Committed(ts))
                    }
                    Err(err) => {
                        let _ = self.gucs.at_eoxact(false, 1);
                        Err(err)
                    }
                }
            }
            TxnBlockState::Idle => Ok(CommitOutcome::NoActiveTransaction),
        }
    }

    /// Strict `COMMIT` for embedded Rust callers: returns [`Error::NoActiveTransaction`] if idle.
    pub fn commit_explicit_strict(&mut self) -> Result<Option<Timestamp>> {
        self.savepoints.clear();
        match self.state {
            TxnBlockState::Idle => Err(Error::NoActiveTransaction),
            TxnBlockState::Aborted => {
                self.txn = None;
                self.state = TxnBlockState::Idle;
                let _ = self.gucs.at_eoxact(false, 1);
                Err(aborted_txn_error())
            }
            TxnBlockState::Explicit | TxnBlockState::Implicit => {
                let Some(tx) = self.txn.take() else {
                    self.state = TxnBlockState::Idle;
                    let _ = self.gucs.at_eoxact(false, 1);
                    return Err(Error::NoActiveTransaction);
                };
                self.state = TxnBlockState::Idle;
                match tx.commit() {
                    Ok(ts) => {
                        let _ = self.gucs.at_eoxact(true, 1);
                        Ok(ts)
                    }
                    Err(err) => {
                        let _ = self.gucs.at_eoxact(false, 1);
                        Err(err)
                    }
                }
            }
        }
    }

    /// PostgreSQL-style `ROLLBACK`: unconditionally aborts any active/aborted transaction and
    /// returns to `Idle`.
    pub fn rollback_explicit(&mut self) {
        self.savepoints.clear();
        self.txn = None;
        self.state = TxnBlockState::Idle;
        let _ = self.gucs.at_eoxact(false, 1);
    }

    /// Strict `ROLLBACK` for embedded Rust callers: returns [`Error::NoActiveTransaction`] if idle.
    pub fn rollback_explicit_strict(&mut self) -> Result<()> {
        self.savepoints.clear();
        if self.state == TxnBlockState::Idle {
            return Err(Error::NoActiveTransaction);
        }
        self.txn = None;
        self.state = TxnBlockState::Idle;
        let _ = self.gucs.at_eoxact(false, 1);
        Ok(())
    }

    /// Immediately rolls back any active implicit transaction (no-op for `Explicit`/`Aborted`/`Idle`).
    pub fn abort_implicit(&mut self) {
        if self.state == TxnBlockState::Implicit {
            self.txn = None;
            self.state = TxnBlockState::Idle;
            self.savepoints.clear();
            let _ = self.gucs.at_eoxact(false, 1);
        }
    }

    /// Commits an active implicit transaction at a Simple Query end or Extended Query `Sync`
    /// boundary. No-op for `Idle`, `Explicit`, and `Aborted`.
    pub fn finish_implicit(&mut self, cancelled: bool) -> Result<()> {
        if self.state != TxnBlockState::Implicit {
            return Ok(());
        }
        let tx = self.txn.take();
        self.state = TxnBlockState::Idle;
        self.savepoints.clear();
        if cancelled {
            drop(tx);
            let _ = self.gucs.at_eoxact(false, 1);
            return Err(Error::cancelled(rizzdb_core::CancelKind::UserRequest));
        }
        if let Some(tx) = tx
            && let Err(err) = tx.commit()
        {
            let _ = self.gucs.at_eoxact(false, 1);
            return Err(err);
        }
        let _ = self.gucs.at_eoxact(true, 1);
        Ok(())
    }

    /// Records a statement error in PostgreSQL transaction block semantics:
    /// - `Explicit`: moves to `Aborted`; keeps `txn` alive only while savepoints exist so
    ///   `ROLLBACK TO SAVEPOINT` can recover `Aborted -> Explicit` while immediately releasing the
    ///   MVCC snapshot pin when no savepoints exist.
    /// - `Implicit`: immediately rolls back to `Idle`.
    /// - `Aborted` / `Idle`: unchanged.
    pub fn mark_error(&mut self) {
        match self.state {
            TxnBlockState::Explicit => {
                if self.savepoints.is_empty() {
                    self.txn = None;
                    let _ = self.gucs.at_eoxact(false, 1);
                }
                self.state = TxnBlockState::Aborted;
            }
            TxnBlockState::Implicit => {
                self.abort_implicit();
            }
            TxnBlockState::Aborted | TxnBlockState::Idle => {}
        }
    }

    /// Establishes a named savepoint inside the active explicit transaction (and marks the
    /// transaction snapshot used so no subsequent lock-wait conflict can invalidate it).
    pub fn savepoint(&mut self, name: &str) -> Result<()> {
        self.check_not_aborted(false)?;
        if self.state != TxnBlockState::Explicit {
            return Err(Error::NoActiveTransaction);
        }
        if name.len() > MAX_SAVEPOINT_NAME_BYTES {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: format!(
                    "savepoint name exceeds maximum length ({MAX_SAVEPOINT_NAME_BYTES} bytes)"
                ),
            });
        }
        if self.savepoints.len() >= MAX_SAVEPOINTS_PER_TXN {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: format!(
                    "too many active savepoints in transaction (limit {MAX_SAVEPOINTS_PER_TXN})"
                ),
            });
        }
        let Some(tx) = self.txn.as_mut() else {
            return Err(Error::NoActiveTransaction);
        };
        let sp = tx.savepoint();
        self.savepoints.push((name.to_owned(), sp));
        self.gucs.new_nest_level();
        Ok(())
    }

    /// Releases the most recent savepoint named `name` (exact-case match) and any savepoints
    /// established after it while keeping their writes in the active explicit transaction.
    pub fn release_savepoint(&mut self, name: &str) -> Result<()> {
        self.check_not_aborted(false)?;
        if self.state != TxnBlockState::Explicit {
            return Err(Error::NoActiveTransaction);
        }
        let Some(idx) = self.savepoints.iter().rposition(|(n, _)| n == name) else {
            return Err(Error::InvalidSavepoint {
                name: name.to_owned(),
            });
        };
        let top_level = self.savepoints.len() + 1;
        let target_level = idx + 2;
        let (_, sp) = self.savepoints.drain(idx..).next().expect("idx < len");
        if let Some(tx) = self.txn.as_mut() {
            tx.release_savepoint(sp);
        }
        for level in (target_level..=top_level).rev() {
            let _ = self.gucs.at_eoxact(true, level);
        }
        Ok(())
    }

    /// Rolls back writes made after the most recent savepoint named `name` (exact-case match),
    /// keeping the savepoint itself active and recovering `Aborted -> Explicit`.
    pub fn rollback_to_savepoint(&mut self, name: &str) -> Result<()> {
        if !self.is_explicit_block() {
            return Err(Error::NoActiveTransaction);
        }
        let Some(idx) = self.savepoints.iter().rposition(|(n, _)| n == name) else {
            return Err(Error::InvalidSavepoint {
                name: name.to_owned(),
            });
        };
        self.savepoints.truncate(idx + 1);
        let (saved_name, sp) = self.savepoints.pop().expect("idx < len");
        let tx = self
            .txn
            .as_mut()
            .expect("txn kept alive while savepoints exist");
        tx.rollback_to(sp);
        self.savepoints.push((saved_name, tx.savepoint()));
        self.state = TxnBlockState::Explicit;
        // Abort GUC frames from idx + 2 upward and re-enter idx + 2 because the named savepoint
        // remains active (matching PostgreSQL's RollbackAndReleaseCurrentSubTransaction + Push).
        let _ = self.gucs.at_eoxact(false, idx + 2);
        self.gucs.new_nest_level();
        Ok(())
    }

    /// Executes a [`PreparedSql`] statement inside this session with unified implicit-transaction
    /// promotion and ADR-0082 lock-wait retry semantics.
    ///
    /// - When `implicit_eligible && self.is_idle() && !prepared.is_maintenance()`, opens an
    ///   implicit transaction so `SELECT`, `SELECT ... FOR UPDATE/SHARE`, DML, and catalog DDL
    ///   share one snapshot and hold row locks across a multi-statement Simple Query or Extended
    ///   Query pipeline until `Sync`.
    /// - Inside an active transaction, samples `tx.can_retry_fresh_snapshot()` **before** running
    ///   the statement and allocates a fresh [`Statement`] via `make_statement` on every attempt.
    ///   Marks `tx.mark_snapshot_used()` on both success and non-retried failure so a subsequent
    ///   statement in embedded mode can never silently advance an already-observed snapshot.
    /// - In autocommit (`Idle`), retries locking `SELECT` and DML up to [`MAX_LOCK_WAIT_RETRIES`]
    ///   times with a fresh transaction and fresh [`Statement`] per attempt.
    ///
    /// Returns the [`SqlResult`] along with the winning [`Statement`] so callers can transfer
    /// result memory reservations (`Statement::keep`).
    pub fn execute_prepared(
        &mut self,
        prepared: &PreparedSql,
        params: &[Value],
        implicit_eligible: bool,
        mut make_statement: impl FnMut(&SessionGucs, &Arc<Mutex<SessionSeqState>>) -> Arc<Statement>,
    ) -> Result<(SqlResult, Arc<Statement>)> {
        self.check_not_aborted(false)?;
        if implicit_eligible && self.state == TxnBlockState::Idle && !prepared.is_maintenance() {
            self.begin_implicit()?;
        }
        let lock_timeout = self.gucs.lock_timeout();
        if let Some(tx) = self.txn.as_mut() {
            let mut attempt = 0usize;
            loop {
                tx.set_lock_timeout(lock_timeout);
                let retry_eligible = tx.can_retry_fresh_snapshot();
                let statement = make_statement(&self.gucs, &self.seq_state);
                let _entered = statement.enter(tx)?;
                match prepared.execute_in_txn(tx, params) {
                    Ok(res) => {
                        tx.mark_snapshot_used();
                        statement.finish()?;
                        return Ok((res, statement));
                    }
                    Err(Error::WriteConflict { .. })
                        if retry_eligible && attempt < MAX_LOCK_WAIT_RETRIES =>
                    {
                        drop(_entered);
                        tx.rollback_to_fresh_snapshot()?;
                        attempt += 1;
                    }
                    Err(e) => {
                        tx.mark_snapshot_used();
                        return Err(e);
                    }
                }
            }
        } else if prepared.is_locking_select() || prepared.is_dml() {
            let engine = self.engine()?;
            let mut attempt = 0usize;
            loop {
                let mut tx = engine.session().begin()?;
                tx.set_lock_timeout(lock_timeout);
                let statement = make_statement(&self.gucs, &self.seq_state);
                let _entered = statement.enter(&tx)?;
                match prepared.execute_in_txn(&mut tx, params) {
                    Ok(res) => {
                        drop(_entered);
                        match tx.commit() {
                            Ok(_) => {
                                statement.finish()?;
                                return Ok((res, statement));
                            }
                            Err(Error::WriteConflict { .. }) if attempt < MAX_LOCK_WAIT_RETRIES => {
                                attempt += 1;
                            }
                            Err(e) => return Err(e),
                        }
                    }
                    Err(Error::WriteConflict { .. }) if attempt < MAX_LOCK_WAIT_RETRIES => {
                        drop(_entered);
                        drop(tx);
                        attempt += 1;
                    }
                    Err(e) => return Err(e),
                }
            }
        } else {
            let engine = self.engine()?;
            let statement = make_statement(&self.gucs, &self.seq_state);
            let res = prepared.execute_with(&engine, params, &statement)?;
            Ok((res, statement))
        }
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)] // multi-threaded lock-wait concurrency test
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};

    use rizzdb_log::SimVfs;
    use rizzdb_txn::{Engine, EngineConfig};

    use super::*;
    use crate::prepare_sql;

    fn test_engine() -> Arc<Engine> {
        let vfs = Arc::new(SimVfs::new(42));
        Arc::new(Engine::create(vfs, EngineConfig::default()).expect("create engine"))
    }

    #[test]
    fn sql_session_tblock_transitions_and_savepoint_recovery() {
        let engine = test_engine();
        let mut s = SqlSession::new(Arc::downgrade(&engine), SessionGucs::default());
        assert_eq!(s.state(), TxnBlockState::Idle);
        assert_eq!(s.ready_status(), b'I');

        // Implicit promotion to explicit preserves transaction and clears no writes.
        s.begin_implicit().expect("implicit");
        assert_eq!(s.state(), TxnBlockState::Implicit);
        assert!(s.begin_implicit().is_err(), "cannot nest implicit txn");
        assert_eq!(s.begin_explicit().expect("promote"), BeginOutcome::Promoted);
        assert_eq!(s.state(), TxnBlockState::Explicit);
        assert_eq!(
            s.begin_explicit().expect("already"),
            BeginOutcome::AlreadyInTransaction
        );
        assert_eq!(s.ready_status(), b'T');

        // Without savepoints, mark_error drops the MVCC txn handle immediately while staying Aborted.
        s.mark_error();
        assert_eq!(s.state(), TxnBlockState::Aborted);
        assert_eq!(s.ready_status(), b'E');
        assert!(s.txn().is_none());
        assert!(s.check_not_aborted(false).is_err());
        assert!(s.check_not_aborted(true).is_ok());
        assert_eq!(
            s.commit_explicit().expect("commit aborted"),
            CommitOutcome::RolledBackAborted
        );
        assert_eq!(s.state(), TxnBlockState::Idle);

        // With savepoints, mark_error keeps the txn alive so ROLLBACK TO SAVEPOINT recovers Aborted -> Explicit.
        assert_eq!(s.begin_explicit().expect("begin"), BeginOutcome::Started);
        assert!(s.txn().expect("tx").can_retry_fresh_snapshot());
        assert!(!s.txn().expect("tx").snapshot_used());
        s.savepoint("sp1").expect("savepoint");
        assert!(
            s.txn().expect("tx").snapshot_used(),
            "SAVEPOINT must mark snapshot_used immediately"
        );
        assert!(
            !s.txn().expect("tx").can_retry_fresh_snapshot(),
            "SAVEPOINT must disable fresh-snapshot retry"
        );
        // Even after RELEASE SAVEPOINT empties the savepoint stack, snapshot_used stays true.
        s.release_savepoint("sp1").expect("release sp1");
        assert!(s.txn().expect("tx").snapshot_used());
        assert!(
            !s.txn().expect("tx").can_retry_fresh_snapshot(),
            "SAVEPOINT + RELEASE SAVEPOINT must still forbid fresh-snapshot retry"
        );

        s.savepoint("sp2").expect("savepoint sp2");
        s.mark_error();
        assert_eq!(s.state(), TxnBlockState::Aborted);
        assert!(s.txn().is_some());
        s.rollback_to_savepoint("sp2").expect("rollback to sp2");
        assert_eq!(s.state(), TxnBlockState::Explicit);
        assert_eq!(s.ready_status(), b'T');
        s.rollback_explicit();
        assert_eq!(s.state(), TxnBlockState::Idle);
    }

    #[test]
    fn sql_session_allocates_fresh_statement_per_retry_and_blocks_retry_after_snapshot_use() {
        let engine = test_engine();
        let create = prepare_sql("CREATE TABLE kv (id INT PRIMARY KEY, v INT)").expect("parse");
        let insert = prepare_sql("INSERT INTO kv VALUES (1, 10)").expect("parse");
        let update_holder = prepare_sql("UPDATE kv SET v = 20 WHERE id = 1").expect("parse");
        let update_waiter = prepare_sql("UPDATE kv SET v = v + 5 WHERE id = 1").expect("parse");
        let select = prepare_sql("SELECT v FROM kv WHERE id = 1").expect("parse");

        create.execute(&engine, &[]).expect("create");
        insert.execute(&engine, &[]).expect("insert");

        // 1. First statement in explicit BEGIN retries after lock wait, allocating a fresh
        //    Statement per attempt and observing the committed value (20 -> 25).
        let mut holder = SqlSession::new(Arc::downgrade(&engine), SessionGucs::default());
        holder.begin_explicit().expect("holder begin");
        holder
            .execute_prepared(&update_holder, &[], false, |_, seq| {
                Arc::new(Statement::new().with_seq_state(Arc::clone(seq)))
            })
            .expect("holder update");

        let engine2 = Arc::clone(&engine);
        let upd2 = update_waiter.clone();
        let started = Arc::new(Barrier::new(2));
        let started2 = Arc::clone(&started);
        let stmt_allocs = Arc::new(AtomicUsize::new(0));
        let stmt_allocs2 = Arc::clone(&stmt_allocs);

        let t = std::thread::spawn(move || {
            let mut waiter = SqlSession::new(Arc::downgrade(&engine2), SessionGucs::default());
            waiter.begin_explicit().expect("waiter begin");
            started2.wait();
            waiter
                .execute_prepared(&upd2, &[], false, |_, seq| {
                    stmt_allocs2.fetch_add(1, Ordering::Relaxed);
                    Arc::new(Statement::new().with_seq_state(Arc::clone(seq)))
                })
                .expect("waiter first-stmt retry succeeds");
            waiter.commit_explicit().expect("waiter commit");
        });

        started.wait();
        // Wait until waiter has begun and entered attempt 0 before committing holder.
        while stmt_allocs.load(Ordering::Acquire) == 0 {
            std::thread::yield_now();
        }
        std::thread::sleep(Duration::from_millis(25));
        holder.commit_explicit().expect("holder commit");
        t.join().expect("join waiter");

        assert!(
            stmt_allocs.load(Ordering::Relaxed) >= 2,
            "expected fresh Statement per ADR-0082 retry attempt, saw {}",
            stmt_allocs.load(Ordering::Relaxed)
        );
        let SqlResult::Query(rs) = select.execute(&engine, &[]).expect("select") else {
            panic!("expected query result");
        };
        assert_eq!(rs.to_rows(), vec![vec![Value::Int32(25)]]);

        // 2. Marking snapshot used (e.g. COPY / SAVEPOINT / streaming SELECT) forbids retry and
        //    surfaces WriteConflict cleanly.
        holder.begin_explicit().expect("holder begin 2");
        holder
            .execute_prepared(&update_holder, &[], false, |_, seq| {
                Arc::new(Statement::new().with_seq_state(Arc::clone(seq)))
            })
            .expect("holder update 2");

        let engine3 = Arc::clone(&engine);
        let upd3 = update_waiter.clone();
        let started3 = Arc::new(Barrier::new(2));
        let started3_c = Arc::clone(&started3);
        let t2 = std::thread::spawn(move || {
            let mut waiter = SqlSession::new(Arc::downgrade(&engine3), SessionGucs::default());
            waiter.begin_explicit().expect("waiter2 begin");
            waiter.mark_snapshot_used();
            started3_c.wait();
            waiter
                .execute_prepared(&upd3, &[], false, |_, seq| {
                    Arc::new(Statement::new().with_seq_state(Arc::clone(seq)))
                })
                .map(|_| ())
        });

        started3.wait();
        std::thread::sleep(Duration::from_millis(25));
        holder.commit_explicit().expect("holder commit 2");
        let err = t2
            .join()
            .expect("join waiter2")
            .expect_err("must return WriteConflict after snapshot use");
        assert!(
            matches!(err, Error::WriteConflict { .. }),
            "expected WriteConflict, got {err:?}"
        );

        // 3. A failing first statement (e.g. DuplicateKey / DivisionByZero in embedded mode where
        //    the caller keeps the transaction open) MUST also mark snapshot_used so statement 2
        //    cannot silently advance the snapshot.
        let mut s = SqlSession::new(Arc::downgrade(&engine), SessionGucs::default());
        s.begin_explicit().expect("begin");
        let div_zero = prepare_sql("SELECT 1 / 0 FROM kv").expect("parse");
        assert!(
            s.execute_prepared(&div_zero, &[], false, |_, seq| {
                Arc::new(Statement::new().with_seq_state(Arc::clone(seq)))
            })
            .is_err()
        );
        assert!(s.txn().expect("tx").snapshot_used());
        assert!(!s.txn().expect("tx").can_retry_fresh_snapshot());
        s.rollback_explicit();
    }

    #[test]
    fn transactional_guc_stack_and_savepoint_transitions() {
        let vfs = Arc::new(SimVfs::new(0x90c5));
        let engine = Arc::new(Engine::create(vfs, EngineConfig::default()).expect("create"));
        let mut s = SqlSession::new(Arc::downgrade(&engine), SessionGucs::default());

        // 1. SET inside txn + ROLLBACK restores pre-txn value and queues GUC_REPORT update.
        s.gucs_mut()
            .set_param("application_name", Some("base"))
            .unwrap();
        let _ = s.gucs_mut().take_param_statuses();
        s.begin_explicit().unwrap();
        s.gucs_mut()
            .set_param_with_action("application_name", Some("in_txn"), GucAction::Set)
            .unwrap();
        s.gucs_mut()
            .set_param_with_action("search_path", Some("s1, public"), GucAction::Set)
            .unwrap();
        assert_eq!(s.gucs().cur().application_name, "in_txn");
        assert_eq!(s.gucs().cur().search_path, "s1, public");
        s.rollback_explicit();
        assert_eq!(s.gucs().cur().application_name, "base");
        assert_eq!(s.gucs().cur().search_path, "\"$user\", public");
        assert_eq!(
            s.gucs_mut().take_param_statuses(),
            vec![("application_name", "base".to_owned())]
        );

        // 2. SET followed by SET LOCAL at same level (SetLocal + masked):
        //    COMMIT restores masked SET value; ROLLBACK restores pre-txn value.
        s.begin_explicit().unwrap();
        s.gucs_mut()
            .set_param_with_action("application_name", Some("outer_set"), GucAction::Set)
            .unwrap();
        s.gucs_mut()
            .set_param_with_action("application_name", Some("inner_local"), GucAction::Local)
            .unwrap();
        assert_eq!(s.gucs().cur().application_name, "inner_local");
        s.commit_explicit().unwrap();
        assert_eq!(s.gucs().cur().application_name, "outer_set");
        assert_eq!(
            s.gucs_mut().take_param_statuses(),
            vec![("application_name", "outer_set".to_owned())]
        );

        // Repeat SET -> SET LOCAL -> ROLLBACK: restores "outer_set" (pre-txn).
        s.begin_explicit().unwrap();
        s.gucs_mut()
            .set_param_with_action("application_name", Some("set2"), GucAction::Set)
            .unwrap();
        s.gucs_mut()
            .set_param_with_action("application_name", Some("local2"), GucAction::Local)
            .unwrap();
        s.rollback_explicit();
        assert_eq!(s.gucs().cur().application_name, "outer_set");
        assert_eq!(
            s.gucs_mut().take_param_statuses(),
            vec![("application_name", "outer_set".to_owned())]
        );

        // 3. Savepoints: ROLLBACK TO SAVEPOINT reverts child SET/SET LOCAL and keeps sp active;
        //    RELEASE SAVEPOINT merges child SET (survives COMMIT) and child LOCAL (reverts on COMMIT).
        s.begin_explicit().unwrap();
        s.gucs_mut()
            .set_param_with_action("application_name", Some("lvl1"), GucAction::Set)
            .unwrap();
        s.savepoint("sp1").unwrap();
        assert_eq!(s.gucs().nest_level(), 2);
        s.gucs_mut()
            .set_param_with_action("application_name", Some("sp1_set"), GucAction::Set)
            .unwrap();
        s.rollback_to_savepoint("sp1").unwrap();
        assert_eq!(s.gucs().nest_level(), 2);
        assert_eq!(s.gucs().cur().application_name, "lvl1");
        assert_eq!(
            s.gucs_mut().take_param_statuses(),
            vec![("application_name", "lvl1".to_owned())]
        );

        // Now SET LOCAL inside sp1, RELEASE sp1 -> merges into lvl1 as SetLocal (masked = lvl1).
        s.gucs_mut()
            .set_param_with_action("application_name", Some("sp1_local"), GucAction::Local)
            .unwrap();
        s.gucs_mut()
            .set_param_with_action("search_path", Some("sp1_sp"), GucAction::Set)
            .unwrap();
        s.release_savepoint("sp1").unwrap();
        assert_eq!(s.gucs().nest_level(), 1);
        assert_eq!(s.gucs().cur().application_name, "sp1_local");
        assert_eq!(s.gucs().cur().search_path, "sp1_sp");
        s.commit_explicit().unwrap();
        assert_eq!(s.gucs().cur().application_name, "lvl1");
        assert_eq!(s.gucs().cur().search_path, "sp1_sp");
        assert_eq!(
            s.gucs_mut().take_param_statuses(),
            vec![("application_name", "lvl1".to_owned())]
        );

        // 4. Error abort (mark_error with no savepoints) restores GUC immediately.
        s.begin_explicit().unwrap();
        s.gucs_mut()
            .set_param_with_action("application_name", Some("will_abort"), GucAction::Set)
            .unwrap();
        s.mark_error();
        assert_eq!(s.gucs().cur().application_name, "lvl1");
        assert_eq!(
            s.gucs_mut().take_param_statuses(),
            vec![("application_name", "lvl1".to_owned())]
        );
        s.rollback_explicit();

        // 5. COMMIT with 1 unreleased savepoint must revert SET LOCAL and emit ParameterStatus.
        s.begin_explicit().unwrap();
        s.savepoint("u1").unwrap();
        s.gucs_mut()
            .set_param_with_action("application_name", Some("u1_local"), GucAction::Local)
            .unwrap();
        s.gucs_mut()
            .set_param_with_action("statement_timeout", Some("100ms"), GucAction::Local)
            .unwrap();
        s.commit_explicit().unwrap();
        assert_eq!(s.gucs().nest_level(), 0);
        assert_eq!(s.gucs().cur().application_name, "lvl1");
        assert_eq!(s.gucs().statement_timeout(), None);
        assert_eq!(
            s.gucs_mut().take_param_statuses(),
            vec![("application_name", "lvl1".to_owned())]
        );

        // 6. COMMIT with 2 unreleased savepoints must fully unwind stack without corrupting next txn.
        s.begin_explicit().unwrap();
        s.savepoint("d1").unwrap();
        s.savepoint("d2").unwrap();
        s.gucs_mut()
            .set_param_with_action("application_name", Some("deep_set"), GucAction::Set)
            .unwrap();
        s.commit_explicit().unwrap();
        assert_eq!(s.gucs().nest_level(), 0);
        assert_eq!(s.gucs().cur().application_name, "deep_set");
        s.begin_explicit().unwrap();
        s.gucs_mut()
            .set_param_with_action("application_name", Some("next_txn"), GucAction::Set)
            .unwrap();
        s.commit_explicit().unwrap();
        assert_eq!(s.gucs().cur().application_name, "next_txn");
    }
}
