//! Virtual `pg_catalog` and `information_schema` system views synthesized on demand from the
//! active MVCC snapshot (`Reader::live_tables` + `Reader::indexes_of`; docs/internals/sql-and-types.md).

mod description;
mod funcs;
mod reader;
mod views;

use rizzdb_core::{
    ColumnDef, DataType, ForeignKeyAction, IndexId, TableDef, TableId, TableStorage,
};

pub(in crate::sql) use description::{
    constraint_name_matches_stored, find_unique_constraint_index, pk_constraint_name_for,
};
pub(in crate::sql) use funcs::{CatalogFnSnapshot, builtin_regtype_name, builtin_regtype_oid};
pub(in crate::sql) use reader::CatalogReader;

/// Reserved `TableId` range for virtual catalog views (below `VirtualReader`'s `u32::MAX`
/// downward CTE/subquery allocation so IDs never collide; docs/internals/sql-and-types.md).
const CATALOG_TABLE_ID_BASE: u32 = 0xFFFF_0000;

/// Synthetic PostgreSQL OID constants (docs/internals/sql-and-types.md).
pub(in crate::sql) const OID_NS_PG_CATALOG: i64 = 11;
pub(in crate::sql) const OID_NS_PUBLIC: i64 = 2200;
pub(in crate::sql) const OID_NS_INFO_SCHEMA: i64 = 13100;
const OID_AM_HEAP: i64 = 2;
const OID_AM_BTREE: i64 = 403;
const OID_ROLE_RIZZDB: i64 = 10;
const OID_DB_RIZZDB: i64 = 16384;
const OID_TS_DEFAULT: i64 = 1663;
const OID_TS_GLOBAL: i64 = 1664;
const OID_COLLATION_DEFAULT: i64 = 100;

const OID_TAG_TABLE: i64 = 1 << 48;
const OID_TAG_VIEW: i64 = 2 << 48;
const OID_TAG_INDEX: i64 = 3 << 48;
const OID_TAG_PK_CON: i64 = 4 << 48;
const OID_TAG_UNIQ_CON: i64 = 5 << 48;
const OID_TAG_CHECK_CON: i64 = 6 << 48;
const OID_TAG_FK_CON: i64 = 7 << 48;
const OID_TAG_ATTRDEF: i64 = 8 << 48;
const OID_TAG_SEQUENCE: i64 = 9 << 48;
const OID_TAG_NAMESPACE: i64 = 10 << 48;

pub(in crate::sql) fn table_oid(id: TableId) -> i64 {
    OID_TAG_TABLE | i64::from(id.get())
}

fn view_oid(idx: usize) -> i64 {
    OID_TAG_VIEW | ((idx as i64) + 1)
}

pub(in crate::sql) fn sec_index_oid(id: IndexId) -> i64 {
    OID_TAG_INDEX | i64::from(id.get())
}

fn pk_con_oid(id: TableId) -> i64 {
    OID_TAG_PK_CON | i64::from(id.get())
}

fn uniq_con_oid(id: IndexId) -> i64 {
    OID_TAG_UNIQ_CON | i64::from(id.get())
}

fn check_con_oid(id: TableId, idx: usize) -> i64 {
    OID_TAG_CHECK_CON | (i64::from(id.get()) << 16) | (idx as i64 & 0xFFFF)
}

fn fk_con_oid(id: TableId, idx: usize) -> i64 {
    OID_TAG_FK_CON | (i64::from(id.get()) << 16) | (idx as i64 & 0xFFFF)
}

fn attrdef_oid(id: TableId, attnum: i64) -> i64 {
    OID_TAG_ATTRDEF | (i64::from(id.get()) << 16) | (attnum & 0xFFFF)
}

fn fnv1a_32(s: &str) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for b in s.as_bytes() {
        h ^= u32::from(b.to_ascii_lowercase());
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

/// Deterministic OID for built-in and persisted user schemas.
pub(in crate::sql) fn namespace_oid(name: &str) -> i64 {
    match name.to_ascii_lowercase().as_str() {
        "pg_catalog" => OID_NS_PG_CATALOG,
        "public" => OID_NS_PUBLIC,
        "information_schema" => OID_NS_INFO_SCHEMA,
        other => OID_TAG_NAMESPACE | i64::from(fnv1a_32(other)),
    }
}

/// Deterministic relation OID for a persisted sequence (`relkind = 'S'`).
pub(in crate::sql) fn sequence_oid(canonical_key: &str) -> i64 {
    OID_TAG_SEQUENCE | i64::from(fnv1a_32(canonical_key))
}

/// Strips a leading `{table_schema}.` prefix that RizzDB embeds in default PK/UNIQUE index names
/// for custom-schema tables (e.g., `"a2_sch.t_pkey"` -> `"t_pkey"`), leaving bare names and
/// `public` schema names unchanged.
pub(in crate::sql) fn bare_index_name<'a>(table_schema: &str, stored_name: &'a str) -> &'a str {
    if table_schema.is_empty() || table_schema.eq_ignore_ascii_case("public") {
        return stored_name;
    }
    let prefix_len = table_schema.len();
    if stored_name.len() > prefix_len + 1
        && stored_name.is_char_boundary(prefix_len)
        && stored_name[..prefix_len].eq_ignore_ascii_case(table_schema)
        && stored_name.as_bytes()[prefix_len] == b'.'
    {
        &stored_name[prefix_len + 1..]
    } else {
        stored_name
    }
}

fn fk_action_code(action: ForeignKeyAction) -> &'static str {
    match action {
        ForeignKeyAction::Restrict => "r",
        ForeignKeyAction::Cascade => "c",
        ForeignKeyAction::SetNull => "n",
        ForeignKeyAction::NoAction => "a",
        ForeignKeyAction::SetDefault => "d",
    }
}

fn fk_action_rule(action: ForeignKeyAction) -> &'static str {
    match action {
        ForeignKeyAction::Restrict => "RESTRICT",
        ForeignKeyAction::Cascade => "CASCADE",
        ForeignKeyAction::SetNull => "SET NULL",
        ForeignKeyAction::NoAction => "NO ACTION",
        ForeignKeyAction::SetDefault => "SET DEFAULT",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub(in crate::sql) enum CatalogView {
    PgNamespace = 0,
    PgClass = 1,
    PgAttribute = 2,
    PgType = 3,
    PgIndex = 4,
    PgConstraint = 5,
    PgAttrdef = 6,
    PgAm = 7,
    PgCollation = 8,
    PgDescription = 9,
    PgTablespace = 10,
    PgRoles = 11,
    PgUser = 12,
    PgDatabase = 13,
    PgTables = 14,
    PgIndexes = 15,
    PgSettings = 16,
    PgInherits = 17,
    PgRules = 18,
    PgTrigger = 19,
    PgEnum = 20,
    PgViews = 21,
    PgMatviews = 22,
    PgSequences = 23,
    InfoSchemata = 24,
    InfoTables = 25,
    InfoColumns = 26,
    InfoTableConstraints = 27,
    InfoKeyColumnUsage = 28,
    InfoReferentialConstraints = 29,
    InfoCheckConstraints = 30,
    InfoViews = 31,
    PgPolicy = 32,
    PgStatisticExt = 33,
    PgPublication = 34,
    PgPublicationRel = 35,
    PgPublicationNamespace = 36,
    PgOpclass = 37,
    PgSequence = 38,
}

impl CatalogView {
    fn from_name(name: &str) -> Option<Self> {
        let lower = name.to_ascii_lowercase();
        let (schema, rel) = match lower.split_once('.') {
            Some((s, r)) => (Some(s), r),
            None => (None, lower.as_str()),
        };
        match (schema, rel) {
            (None | Some("pg_catalog"), "pg_namespace") => Some(Self::PgNamespace),
            (None | Some("pg_catalog"), "pg_class") => Some(Self::PgClass),
            (None | Some("pg_catalog"), "pg_attribute") => Some(Self::PgAttribute),
            (None | Some("pg_catalog"), "pg_type") => Some(Self::PgType),
            (None | Some("pg_catalog"), "pg_index") => Some(Self::PgIndex),
            (None | Some("pg_catalog"), "pg_constraint") => Some(Self::PgConstraint),
            (None | Some("pg_catalog"), "pg_attrdef") => Some(Self::PgAttrdef),
            (None | Some("pg_catalog"), "pg_am") => Some(Self::PgAm),
            (None | Some("pg_catalog"), "pg_collation") => Some(Self::PgCollation),
            (None | Some("pg_catalog"), "pg_description") => Some(Self::PgDescription),
            (None | Some("pg_catalog"), "pg_tablespace") => Some(Self::PgTablespace),
            (None | Some("pg_catalog"), "pg_roles" | "pg_authid") => Some(Self::PgRoles),
            (None | Some("pg_catalog"), "pg_user") => Some(Self::PgUser),
            (None | Some("pg_catalog"), "pg_database") => Some(Self::PgDatabase),
            (None | Some("pg_catalog"), "pg_tables") => Some(Self::PgTables),
            (None | Some("pg_catalog"), "pg_indexes") => Some(Self::PgIndexes),
            (None | Some("pg_catalog"), "pg_settings") => Some(Self::PgSettings),
            (None | Some("pg_catalog"), "pg_inherits") => Some(Self::PgInherits),
            (None | Some("pg_catalog"), "pg_rules") => Some(Self::PgRules),
            (None | Some("pg_catalog"), "pg_trigger") => Some(Self::PgTrigger),
            (None | Some("pg_catalog"), "pg_enum") => Some(Self::PgEnum),
            (None | Some("pg_catalog"), "pg_views") => Some(Self::PgViews),
            (None | Some("pg_catalog"), "pg_matviews") => Some(Self::PgMatviews),
            (None | Some("pg_catalog"), "pg_sequences") => Some(Self::PgSequences),
            (None | Some("pg_catalog"), "pg_policy") => Some(Self::PgPolicy),
            (None | Some("pg_catalog"), "pg_statistic_ext") => Some(Self::PgStatisticExt),
            (None | Some("pg_catalog"), "pg_publication") => Some(Self::PgPublication),
            (None | Some("pg_catalog"), "pg_publication_rel") => Some(Self::PgPublicationRel),
            (None | Some("pg_catalog"), "pg_publication_namespace") => {
                Some(Self::PgPublicationNamespace)
            }
            (None | Some("pg_catalog"), "pg_opclass") => Some(Self::PgOpclass),
            (None | Some("pg_catalog"), "pg_sequence") => Some(Self::PgSequence),
            (Some("information_schema"), "schemata") => Some(Self::InfoSchemata),
            (Some("information_schema"), "tables") => Some(Self::InfoTables),
            (Some("information_schema"), "columns") => Some(Self::InfoColumns),
            (Some("information_schema"), "table_constraints") => Some(Self::InfoTableConstraints),
            (Some("information_schema"), "key_column_usage") => Some(Self::InfoKeyColumnUsage),
            (Some("information_schema"), "referential_constraints") => {
                Some(Self::InfoReferentialConstraints)
            }
            (Some("information_schema"), "check_constraints") => Some(Self::InfoCheckConstraints),
            (Some("information_schema"), "views") => Some(Self::InfoViews),
            _ => None,
        }
    }

    fn table_id(self) -> TableId {
        TableId::new(CATALOG_TABLE_ID_BASE + self as u32)
    }

    pub(super) fn is_view(id: TableId) -> bool {
        Self::from_table_id(id).is_some()
    }

    pub(in crate::sql) fn from_table_id(id: TableId) -> Option<Self> {
        let raw = id.get();
        let offset = raw.checked_sub(CATALOG_TABLE_ID_BASE)?;
        match offset {
            0 => Some(Self::PgNamespace),
            1 => Some(Self::PgClass),
            2 => Some(Self::PgAttribute),
            3 => Some(Self::PgType),
            4 => Some(Self::PgIndex),
            5 => Some(Self::PgConstraint),
            6 => Some(Self::PgAttrdef),
            7 => Some(Self::PgAm),
            8 => Some(Self::PgCollation),
            9 => Some(Self::PgDescription),
            10 => Some(Self::PgTablespace),
            11 => Some(Self::PgRoles),
            12 => Some(Self::PgUser),
            13 => Some(Self::PgDatabase),
            14 => Some(Self::PgTables),
            15 => Some(Self::PgIndexes),
            16 => Some(Self::PgSettings),
            17 => Some(Self::PgInherits),
            18 => Some(Self::PgRules),
            19 => Some(Self::PgTrigger),
            20 => Some(Self::PgEnum),
            21 => Some(Self::PgViews),
            22 => Some(Self::PgMatviews),
            23 => Some(Self::PgSequences),
            24 => Some(Self::InfoSchemata),
            25 => Some(Self::InfoTables),
            26 => Some(Self::InfoColumns),
            27 => Some(Self::InfoTableConstraints),
            28 => Some(Self::InfoKeyColumnUsage),
            29 => Some(Self::InfoReferentialConstraints),
            30 => Some(Self::InfoCheckConstraints),
            31 => Some(Self::InfoViews),
            32 => Some(Self::PgPolicy),
            33 => Some(Self::PgStatisticExt),
            34 => Some(Self::PgPublication),
            35 => Some(Self::PgPublicationRel),
            36 => Some(Self::PgPublicationNamespace),
            37 => Some(Self::PgOpclass),
            38 => Some(Self::PgSequence),
            _ => None,
        }
    }

    fn canonical_name(self) -> &'static str {
        match self {
            Self::PgNamespace => "pg_namespace",
            Self::PgClass => "pg_class",
            Self::PgAttribute => "pg_attribute",
            Self::PgType => "pg_type",
            Self::PgIndex => "pg_index",
            Self::PgConstraint => "pg_constraint",
            Self::PgAttrdef => "pg_attrdef",
            Self::PgAm => "pg_am",
            Self::PgCollation => "pg_collation",
            Self::PgDescription => "pg_description",
            Self::PgTablespace => "pg_tablespace",
            Self::PgRoles => "pg_roles",
            Self::PgUser => "pg_user",
            Self::PgDatabase => "pg_database",
            Self::PgTables => "pg_tables",
            Self::PgIndexes => "pg_indexes",
            Self::PgSettings => "pg_settings",
            Self::PgInherits => "pg_inherits",
            Self::PgRules => "pg_rules",
            Self::PgTrigger => "pg_trigger",
            Self::PgEnum => "pg_enum",
            Self::PgViews => "pg_views",
            Self::PgMatviews => "pg_matviews",
            Self::PgSequences => "pg_sequences",
            Self::PgPolicy => "pg_policy",
            Self::PgStatisticExt => "pg_statistic_ext",
            Self::PgPublication => "pg_publication",
            Self::PgPublicationRel => "pg_publication_rel",
            Self::PgPublicationNamespace => "pg_publication_namespace",
            Self::PgOpclass => "pg_opclass",
            Self::PgSequence => "pg_sequence",
            Self::InfoSchemata => "schemata",
            Self::InfoTables => "tables",
            Self::InfoColumns => "columns",
            Self::InfoTableConstraints => "table_constraints",
            Self::InfoKeyColumnUsage => "key_column_usage",
            Self::InfoReferentialConstraints => "referential_constraints",
            Self::InfoCheckConstraints => "check_constraints",
            Self::InfoViews => "views",
        }
    }

    fn schema_name(self) -> &'static str {
        match self {
            Self::InfoSchemata
            | Self::InfoTables
            | Self::InfoColumns
            | Self::InfoTableConstraints
            | Self::InfoKeyColumnUsage
            | Self::InfoReferentialConstraints
            | Self::InfoCheckConstraints
            | Self::InfoViews => "information_schema",
            _ => "pg_catalog",
        }
    }

    fn schema_cols(self) -> &'static [(&'static str, DataType)] {
        use DataType::{Bool, Int64, Text};
        match self {
            Self::PgNamespace => &[
                ("oid", Int64),
                ("nspname", Text),
                ("nspowner", Int64),
                ("nspacl", Text),
            ],
            Self::PgClass => &[
                ("oid", Int64),
                ("relname", Text),
                ("relnamespace", Int64),
                ("reltype", Int64),
                ("reloftype", Int64),
                ("relowner", Int64),
                ("relam", Int64),
                ("relfilenode", Int64),
                ("reltablespace", Int64),
                ("relpages", Int64),
                ("reltuples", DataType::Float64),
                ("relallvisible", Int64),
                ("reltoastrelid", Int64),
                ("relhasindex", Bool),
                ("relisshared", Bool),
                ("relpersistence", Text),
                ("relkind", Text),
                ("relnatts", Int64),
                ("relchecks", Int64),
                ("relhasrules", Bool),
                ("relhastriggers", Bool),
                ("relhassubclass", Bool),
                ("relrowsecurity", Bool),
                ("relforcerowsecurity", Bool),
                ("relispopulated", Bool),
                ("relreplident", Text),
                ("relispartition", Bool),
                (
                    "reloptions",
                    DataType::Array(rizzdb_core::ArrayElemType::Text),
                ),
                ("relpartbound", Text),
            ],
            Self::PgAttribute => &[
                ("attrelid", Int64),
                ("attname", Text),
                ("atttypid", Int64),
                ("attstattarget", Int64),
                ("attlen", Int64),
                ("attnum", Int64),
                ("attndims", Int64),
                ("attcacheoff", Int64),
                ("atttypmod", Int64),
                ("attbyval", Bool),
                ("attstorage", Text),
                ("attalign", Text),
                ("attnotnull", Bool),
                ("atthasdef", Bool),
                ("atthasmissing", Bool),
                ("attidentity", Text),
                ("attgenerated", Text),
                ("attisdropped", Bool),
                ("attislocal", Bool),
                ("attinhcount", Int64),
                ("attcollation", Int64),
            ],
            Self::PgType => &[
                ("oid", Int64),
                ("typname", Text),
                ("typnamespace", Int64),
                ("typowner", Int64),
                ("typlen", Int64),
                ("typbyval", Bool),
                ("typtype", Text),
                ("typcategory", Text),
                ("typispreferred", Bool),
                ("typisdefined", Bool),
                ("typdelim", Text),
                ("typrelid", Int64),
                ("typelem", Int64),
                ("typarray", Int64),
                ("typbasetype", Int64),
                ("typtypmod", Int64),
                ("typnotnull", Bool),
                ("typcollation", Int64),
                ("typdefault", Text),
            ],
            Self::PgIndex => &[
                ("indexrelid", Int64),
                ("indrelid", Int64),
                ("indnatts", Int64),
                ("indnkeyatts", Int64),
                ("indisunique", Bool),
                ("indnullsnotdistinct", Bool),
                ("indisprimary", Bool),
                ("indisexclusion", Bool),
                ("indimmediate", Bool),
                ("indisclustered", Bool),
                ("indisvalid", Bool),
                ("indcheckxmin", Bool),
                ("indisready", Bool),
                ("indislive", Bool),
                ("indisreplident", Bool),
                ("indkey", DataType::Array(rizzdb_core::ArrayElemType::Int16)),
                (
                    "indcollation",
                    DataType::Array(rizzdb_core::ArrayElemType::Int64),
                ),
                (
                    "indclass",
                    DataType::Array(rizzdb_core::ArrayElemType::Int64),
                ),
                // Emitted as space-separated text (`"0 3"`) matching PostgreSQL `int2vector` wire
                // text required by SQLAlchemy's `_SpaceVector` processor.
                ("indoption", Text),
                ("indexprs", Text),
                ("indpred", Text),
            ],
            Self::PgConstraint => &[
                ("oid", Int64),
                ("conname", Text),
                ("connamespace", Int64),
                ("contype", Text),
                ("condeferrable", Bool),
                ("condeferred", Bool),
                ("convalidated", Bool),
                ("conrelid", Int64),
                ("contypid", Int64),
                ("conindid", Int64),
                ("conparentid", Int64),
                ("confrelid", Int64),
                ("confupdtype", Text),
                ("confdeltype", Text),
                ("confmatchtype", Text),
                ("conislocal", Bool),
                ("coninhcount", Int64),
                ("connoinherit", Bool),
                ("conenforced", Bool),
                ("conperiod", Bool),
                ("conkey", DataType::Array(rizzdb_core::ArrayElemType::Int16)),
                (
                    "confkey",
                    DataType::Array(rizzdb_core::ArrayElemType::Int16),
                ),
                ("conbin", Text),
            ],
            Self::PgAttrdef => &[
                ("oid", Int64),
                ("adrelid", Int64),
                ("adnum", Int64),
                ("adbin", Text),
            ],
            Self::PgAm => &[("oid", Int64), ("amname", Text), ("amtype", Text)],
            Self::PgCollation => &[("oid", Int64), ("collname", Text), ("collnamespace", Int64)],
            Self::PgDescription => &[
                ("objoid", Int64),
                ("classoid", Int64),
                ("objsubid", Int64),
                ("description", Text),
            ],
            Self::PgTablespace => &[("oid", Int64), ("spcname", Text), ("spcowner", Int64)],
            Self::PgRoles => &[
                ("oid", Int64),
                ("rolname", Text),
                ("rolsuper", Bool),
                ("rolcanlogin", Bool),
            ],
            Self::PgUser => &[("usename", Text), ("usesysid", Int64), ("usesuper", Bool)],
            Self::PgDatabase => &[
                ("oid", Int64),
                ("datname", Text),
                ("datdba", Int64),
                ("encoding", Int64),
                ("datcollate", Text),
                ("datctype", Text),
                ("datistemplate", Bool),
                ("datallowconn", Bool),
            ],
            Self::PgTables => &[
                ("schemaname", Text),
                ("tablename", Text),
                ("tableowner", Text),
                ("tablespace", Text),
                ("hasindexes", Bool),
                ("hasrules", Bool),
                ("hastriggers", Bool),
                ("rowsecurity", Bool),
            ],
            Self::PgIndexes => &[
                ("schemaname", Text),
                ("tablename", Text),
                ("indexname", Text),
                ("tablespace", Text),
                ("indexdef", Text),
            ],
            Self::PgSettings => &[
                ("name", Text),
                ("setting", Text),
                ("unit", Text),
                ("category", Text),
                ("short_desc", Text),
            ],
            Self::PgInherits => &[
                ("inhrelid", Int64),
                ("inhparent", Int64),
                ("inhseqno", Int64),
                ("inhdetachpending", Bool),
            ],
            Self::PgRules => &[
                ("schemaname", Text),
                ("tablename", Text),
                ("rulename", Text),
                ("definition", Text),
            ],
            Self::PgTrigger => &[
                ("oid", Int64),
                ("tgrelid", Int64),
                ("tgname", Text),
                ("tgisinternal", Bool),
                ("tgenabled", Text),
                ("tgparentid", Int64),
            ],
            Self::PgEnum => &[
                ("oid", Int64),
                ("enumtypid", Int64),
                ("enumsortorder", DataType::Float64),
                ("enumlabel", Text),
            ],
            Self::PgViews => &[
                ("schemaname", Text),
                ("viewname", Text),
                ("viewowner", Text),
                ("definition", Text),
            ],
            Self::PgMatviews => &[
                ("schemaname", Text),
                ("matviewname", Text),
                ("matviewowner", Text),
                ("definition", Text),
            ],
            Self::PgSequences => &[
                ("schemaname", Text),
                ("sequencename", Text),
                ("sequenceowner", Text),
                ("data_type", Text),
                ("start_value", Int64),
                ("min_value", Int64),
                ("max_value", Int64),
                ("increment_by", Int64),
                ("cycle", Bool),
                ("cache_size", Int64),
                ("last_value", Int64),
            ],
            Self::InfoSchemata => &[
                ("catalog_name", Text),
                ("schema_name", Text),
                ("schema_owner", Text),
            ],
            Self::InfoTables => &[
                ("table_catalog", Text),
                ("table_schema", Text),
                ("table_name", Text),
                ("table_type", Text),
            ],
            Self::InfoColumns => &[
                ("table_catalog", Text),
                ("table_schema", Text),
                ("table_name", Text),
                ("column_name", Text),
                ("ordinal_position", Int64),
                ("column_default", Text),
                ("is_nullable", Text),
                ("data_type", Text),
                ("character_maximum_length", Int64),
                ("numeric_precision", Int64),
                ("numeric_scale", Int64),
                ("udt_catalog", Text),
                ("udt_schema", Text),
                ("udt_name", Text),
                ("is_identity", Text),
                ("is_generated", Text),
            ],
            Self::InfoTableConstraints => &[
                ("constraint_catalog", Text),
                ("constraint_schema", Text),
                ("constraint_name", Text),
                ("table_catalog", Text),
                ("table_schema", Text),
                ("table_name", Text),
                ("constraint_type", Text),
                ("is_deferrable", Text),
                ("initially_deferred", Text),
                ("enforced", Text),
            ],
            Self::InfoKeyColumnUsage => &[
                ("constraint_catalog", Text),
                ("constraint_schema", Text),
                ("constraint_name", Text),
                ("table_catalog", Text),
                ("table_schema", Text),
                ("table_name", Text),
                ("column_name", Text),
                ("ordinal_position", Int64),
                ("position_in_unique_constraint", Int64),
            ],
            Self::InfoReferentialConstraints => &[
                ("constraint_catalog", Text),
                ("constraint_schema", Text),
                ("constraint_name", Text),
                ("unique_constraint_catalog", Text),
                ("unique_constraint_schema", Text),
                ("unique_constraint_name", Text),
                ("match_option", Text),
                ("update_rule", Text),
                ("delete_rule", Text),
            ],
            Self::InfoCheckConstraints => &[
                ("constraint_catalog", Text),
                ("constraint_schema", Text),
                ("constraint_name", Text),
                ("check_clause", Text),
            ],
            Self::InfoViews => &[
                ("table_catalog", Text),
                ("table_schema", Text),
                ("table_name", Text),
                ("view_definition", Text),
            ],
            Self::PgPolicy => &[
                ("oid", Int64),
                ("polname", Text),
                ("polrelid", Int64),
                ("polcmd", Text),
                ("polpermissive", Bool),
                (
                    "polroles",
                    DataType::Array(rizzdb_core::ArrayElemType::Int64),
                ),
                ("polqual", Text),
                ("polwithcheck", Text),
            ],
            Self::PgStatisticExt => &[
                ("oid", Int64),
                ("stxrelid", Int64),
                ("stxname", Text),
                ("stxnamespace", Int64),
                ("stxowner", Int64),
                ("stxstattarget", Int64),
                (
                    "stxkeys",
                    DataType::Array(rizzdb_core::ArrayElemType::Int16),
                ),
                ("stxkind", DataType::Array(rizzdb_core::ArrayElemType::Text)),
                ("stxexprs", Text),
            ],
            Self::PgPublication => &[
                ("oid", Int64),
                ("pubname", Text),
                ("pubowner", Int64),
                ("puballtables", Bool),
                ("puballsequences", Bool),
            ],
            Self::PgPublicationRel => &[
                ("oid", Int64),
                ("prpubid", Int64),
                ("prrelid", Int64),
                ("prqual", Text),
                (
                    "prattrs",
                    DataType::Array(rizzdb_core::ArrayElemType::Int16),
                ),
                ("prexcept", Bool),
            ],
            Self::PgPublicationNamespace => {
                &[("oid", Int64), ("pnpubid", Int64), ("pnnspid", Int64)]
            }
            Self::PgOpclass => &[
                ("oid", Int64),
                ("opcmethod", Int64),
                ("opcname", Text),
                ("opcnamespace", Int64),
                ("opcowner", Int64),
                ("opcfamily", Int64),
                ("opcintype", Int64),
                ("opcdefault", Bool),
                ("opckeytype", Int64),
            ],
            Self::PgSequence => &[
                ("seqrelid", Int64),
                ("seqtypid", Int64),
                ("seqstart", Int64),
                ("seqincrement", Int64),
                ("seqmax", Int64),
                ("seqmin", Int64),
                ("seqcache", Int64),
                ("seqcycle", Bool),
            ],
        }
    }

    fn table_def(self) -> TableDef {
        let columns = self
            .schema_cols()
            .iter()
            .map(|(name, dt)| ColumnDef {
                name: (*name).to_owned(),
                data_type: *dt,
                nullable: true,
            })
            .collect();
        TableDef {
            id: self.table_id(),
            name: self.canonical_name().to_owned(),
            columns,
            primary_key: Vec::new(),
            primary_key_index: None,
            storage: TableStorage::Reference,
            evolution: Default::default(),
            constraints: Default::default(),
        }
    }
}
