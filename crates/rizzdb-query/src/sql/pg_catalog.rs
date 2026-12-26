//! Virtual `pg_catalog` and `information_schema` system views synthesized on demand from the
//! active MVCC snapshot (`Reader::live_tables` + `Reader::indexes_of`; ADR-0057).

use std::collections::HashMap;

use rizzdb_core::{
    Batch, Column, ColumnDef, ColumnId, DataType, ForeignKeyAction, IndexDef, IndexId, KeyRange,
    Result, Row, RowId, TableDef, TableId, TableStorage, Value, ValueRange,
};

use crate::reader::{Batches, Reader};

use rizzdb_exec::fk_display_name;

/// Reserved `TableId` range for virtual catalog views (below `VirtualReader`'s `u32::MAX`
/// downward CTE/subquery allocation so IDs never collide; ADR-0057).
const CATALOG_TABLE_ID_BASE: u32 = 0xFFFF_0000;

/// Synthetic PostgreSQL OID constants (ADR-0057).
pub(super) const OID_NS_PG_CATALOG: i64 = 11;
pub(super) const OID_NS_PUBLIC: i64 = 2200;
pub(super) const OID_NS_INFO_SCHEMA: i64 = 13100;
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

pub(super) fn table_oid(id: TableId) -> i64 {
    OID_TAG_TABLE | i64::from(id.get())
}

fn view_oid(idx: usize) -> i64 {
    OID_TAG_VIEW | ((idx as i64) + 1)
}

pub(super) fn sec_index_oid(id: IndexId) -> i64 {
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
pub(super) fn namespace_oid(name: &str) -> i64 {
    match name.to_ascii_lowercase().as_str() {
        "pg_catalog" => OID_NS_PG_CATALOG,
        "public" => OID_NS_PUBLIC,
        "information_schema" => OID_NS_INFO_SCHEMA,
        other => OID_TAG_NAMESPACE | i64::from(fnv1a_32(other)),
    }
}

/// Deterministic relation OID for a persisted sequence (`relkind = 'S'`).
pub(super) fn sequence_oid(canonical_key: &str) -> i64 {
    OID_TAG_SEQUENCE | i64::from(fnv1a_32(canonical_key))
}

fn fk_action_code(action: ForeignKeyAction) -> &'static str {
    match action {
        ForeignKeyAction::Restrict => "r",
        ForeignKeyAction::Cascade => "c",
        ForeignKeyAction::SetNull => "n",
        ForeignKeyAction::NoAction => "a",
    }
}

fn fk_action_rule(action: ForeignKeyAction) -> &'static str {
    match action {
        ForeignKeyAction::Restrict => "RESTRICT",
        ForeignKeyAction::Cascade => "CASCADE",
        ForeignKeyAction::SetNull => "SET NULL",
        ForeignKeyAction::NoAction => "NO ACTION",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub(super) enum CatalogView {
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

    pub(super) fn from_table_id(id: TableId) -> Option<Self> {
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

/// Computes the 1-based PostgreSQL `attnum` of live column `cid` inside `def`.
fn attnum_of(def: &TableDef, cid: ColumnId) -> i64 {
    def.live_columns()
        .enumerate()
        .find(|(_, (id, _))| *id == cid)
        .map_or(i64::from(cid.get()) + 1, |(pos, _)| (pos as i64) + 1)
}

fn int2_array_val(nums: &[i64]) -> Value {
    let vals: Vec<Value> = nums.iter().map(|&n| Value::Int16(n as i16)).collect();
    Value::Array(
        rizzdb_core::ArrayVal::from_1d(rizzdb_core::ArrayElemType::Int16, &vals)
            .expect("valid int2 array"),
    )
}

fn int2_vector_val(nums: &[i64]) -> Value {
    if nums.is_empty() {
        return Value::Array(rizzdb_core::ArrayVal::empty(
            rizzdb_core::ArrayElemType::Int16,
        ));
    }
    let vals: Vec<Value> = nums.iter().map(|&n| Value::Int16(n as i16)).collect();
    Value::Array(
        rizzdb_core::ArrayVal::from_values(
            rizzdb_core::ArrayElemType::Int16,
            &[vals.len()],
            &[0],
            &vals,
        )
        .expect("valid int2vector"),
    )
}

fn int64_vector_val(nums: &[i64]) -> Value {
    if nums.is_empty() {
        return Value::Array(rizzdb_core::ArrayVal::empty(
            rizzdb_core::ArrayElemType::Int64,
        ));
    }
    let vals: Vec<Value> = nums.iter().map(|&n| Value::Int64(n)).collect();
    Value::Array(
        rizzdb_core::ArrayVal::from_values(
            rizzdb_core::ArrayElemType::Int64,
            &[vals.len()],
            &[0],
            &vals,
        )
        .expect("valid oidvector"),
    )
}

fn format_sec_indexdef(def: &TableDef, ix: &IndexDef) -> String {
    let unique = if ix.is_unique() { "UNIQUE " } else { "" };
    let (schema, bare) = rizzdb_core::split_schema_name(&def.name);
    let cols = ix
        .columns()
        .iter()
        .map(|cid| rizzdb_sql::quote_sql_ident_if_needed(&def.columns[cid.index()].name))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "CREATE {unique}INDEX {} ON {} USING btree ({cols})",
        rizzdb_sql::quote_sql_ident_if_needed(&ix.name),
        rizzdb_sql::quote_qualified_ident_if_needed(schema, bare),
    )
}

fn format_pk_constraintdef(def: &TableDef) -> String {
    let cols = def
        .primary_key
        .iter()
        .map(|cid| rizzdb_sql::quote_sql_ident_if_needed(&def.columns[cid.index()].name))
        .collect::<Vec<_>>()
        .join(", ");
    format!("PRIMARY KEY ({cols})")
}

fn format_unique_constraintdef(def: &TableDef, ix: &IndexDef) -> String {
    let cols = ix
        .columns()
        .iter()
        .map(|cid| rizzdb_sql::quote_sql_ident_if_needed(&def.columns[cid.index()].name))
        .collect::<Vec<_>>()
        .join(", ");
    format!("UNIQUE ({cols})")
}

fn format_fk_constraintdef(
    child_def: &TableDef,
    parent_def: Option<&TableDef>,
    fk: &rizzdb_core::ForeignKeyConstraint,
) -> String {
    let ccols = fk
        .columns
        .iter()
        .map(|cid| rizzdb_sql::quote_sql_ident_if_needed(&child_def.columns[cid.index()].name))
        .collect::<Vec<_>>()
        .join(", ");
    let (pname, pcols) = match parent_def {
        Some(pdef) => {
            let (pschema, pbare) = rizzdb_core::split_schema_name(&pdef.name);
            let target = if pschema.eq_ignore_ascii_case("public") {
                rizzdb_sql::quote_sql_ident_if_needed(pbare)
            } else {
                rizzdb_sql::quote_qualified_ident_if_needed(pschema, pbare)
            };
            (
                target,
                fk.parent_columns
                    .iter()
                    .map(|cid| {
                        rizzdb_sql::quote_sql_ident_if_needed(&pdef.columns[cid.index()].name)
                    })
                    .collect::<Vec<_>>()
                    .join(", "),
            )
        }
        None => ("unknown".to_owned(), String::new()),
    };
    let mut s = format!("FOREIGN KEY ({ccols}) REFERENCES {pname}({pcols})");
    if fk.on_update != ForeignKeyAction::NoAction {
        s.push_str(&format!(" ON UPDATE {}", fk_action_rule(fk.on_update)));
    }
    if fk.on_delete != ForeignKeyAction::NoAction {
        s.push_str(&format!(" ON DELETE {}", fk_action_rule(fk.on_delete)));
    }
    s
}

/// Snapshot-scoped lookup tables for `pg_get_constraintdef`, `pg_get_indexdef`, `::regclass`,
/// `pg_table_is_visible`, `current_schema(s)`, `pg_get_serial_sequence`, and sequence functions
/// (ADR-0057).
pub(super) struct CatalogFnSnapshot {
    constraint_defs: HashMap<i64, String>,
    index_defs: HashMap<i64, String>,
    index_cols: HashMap<i64, Vec<String>>,
    /// OID -> canonical internal key (`"tbl"` in `public`, `"schema.tbl"` otherwise).
    table_names: HashMap<i64, String>,
    /// OID -> `(schema_lower, bare_name_lower)` for tables, views, sequences, and indexes.
    rel_schemas: HashMap<i64, (String, String)>,
    /// Live user schemas (excluding implicit `public`).
    schemas: Vec<String>,
    /// Session `search_path` list.
    search_path: Vec<String>,
    /// `(table_key_lower, col_lower)` -> canonical sequence key for `pg_get_serial_sequence`.
    serial_sequences: HashMap<(String, String), String>,
    /// Live sequence keys (lowercased) for name resolution.
    seq_keys: std::collections::BTreeSet<String>,
    /// `'static` handle to advance/set sequences against the transaction.
    seq_accessor: Option<rizzdb_txn::SequenceAccessor>,
    /// Shared per-session `currval`/`lastval` state.
    seq_state: std::sync::Arc<std::sync::Mutex<crate::budget::SessionSeqState>>,
}

impl Default for CatalogFnSnapshot {
    fn default() -> Self {
        Self {
            constraint_defs: HashMap::new(),
            index_defs: HashMap::new(),
            index_cols: HashMap::new(),
            table_names: HashMap::new(),
            rel_schemas: HashMap::new(),
            schemas: Vec::new(),
            search_path: vec!["public".to_owned()],
            serial_sequences: HashMap::new(),
            seq_keys: std::collections::BTreeSet::new(),
            seq_accessor: None,
            // lock: leaf (held only to read/update per-session currval/lastval map)
            seq_state: std::sync::Arc::new(std::sync::Mutex::new(
                crate::budget::SessionSeqState::default(),
            )),
        }
    }
}

impl CatalogFnSnapshot {
    /// The definitions, schemas, sequences, and session state of the catalog `reader` sees.
    pub(super) fn of(reader: &(impl Reader + ?Sized)) -> Self {
        let tables = reader.live_tables();
        let views = reader.live_views();
        let sequences = reader.live_sequences();
        let schemas = reader.live_schemas();
        let by_id: HashMap<TableId, &TableDef> = tables.iter().map(|t| (t.id, t)).collect();
        let mut snap = CatalogFnSnapshot {
            schemas,
            seq_accessor: reader.sequence_accessor(),
            ..CatalogFnSnapshot::default()
        };
        let shared = reader.statement();
        if let Some(stmt) = crate::Statement::of(&shared) {
            snap.search_path = stmt.search_path().to_vec();
            snap.seq_state = std::sync::Arc::clone(stmt.seq_state());
        }
        for def in &tables {
            let oid = table_oid(def.id);
            let (sch, bare) = rizzdb_core::split_schema_name(&def.name);
            snap.table_names.insert(oid, def.name.clone());
            snap.rel_schemas
                .insert(oid, (sch.to_ascii_lowercase(), bare.to_ascii_lowercase()));
            if def.has_primary_key() {
                snap.constraint_defs
                    .insert(pk_con_oid(def.id), format_pk_constraintdef(def));
            }
            for ix in reader.indexes_of(def.id) {
                let ix_oid = sec_index_oid(ix.id);
                snap.rel_schemas.insert(
                    ix_oid,
                    (sch.to_ascii_lowercase(), ix.name.to_ascii_lowercase()),
                );
                snap.index_defs
                    .insert(ix_oid, format_sec_indexdef(def, &ix));
                snap.index_cols.insert(
                    ix_oid,
                    ix.columns()
                        .iter()
                        .map(|cid| def.columns[cid.index()].name.clone())
                        .collect(),
                );
                if ix.is_unique() && !ix.is_primary_key_of(def) {
                    snap.constraint_defs
                        .insert(uniq_con_oid(ix.id), format_unique_constraintdef(def, &ix));
                }
            }
            for (k, chk) in def.constraints.checks.iter().enumerate() {
                snap.constraint_defs
                    .insert(check_con_oid(def.id, k), format!("CHECK ({})", chk.expr));
            }
            for (k, fk) in def.constraints.foreign_keys.iter().enumerate() {
                let pdef = by_id.get(&fk.parent_table).copied();
                snap.constraint_defs.insert(
                    fk_con_oid(def.id, k),
                    format_fk_constraintdef(def, pdef, fk),
                );
            }
        }
        for (i, vdef) in views.iter().enumerate() {
            let oid = view_oid(i);
            let (sch, bare) = rizzdb_core::split_schema_name(&vdef.name);
            snap.table_names.insert(oid, vdef.name.clone());
            snap.rel_schemas
                .insert(oid, (sch.to_ascii_lowercase(), bare.to_ascii_lowercase()));
        }
        for seq in &sequences {
            let oid = sequence_oid(&seq.name);
            let (sch, bare) = rizzdb_core::split_schema_name(&seq.name);
            snap.table_names.insert(oid, seq.name.clone());
            snap.rel_schemas
                .insert(oid, (sch.to_ascii_lowercase(), bare.to_ascii_lowercase()));
            snap.seq_keys.insert(seq.name.to_ascii_lowercase());
            let resolved_owner = if let Some((tid, cid)) = seq.owned_by_id {
                tables.iter().find(|t| t.id == tid).and_then(|t| {
                    t.live_columns()
                        .find(|(c, _)| *c == cid)
                        .map(|(_, col)| (t.name.as_str(), col.name.as_str()))
                })
            } else {
                seq.owned_by.as_ref().map(|(t, c)| (t.as_str(), c.as_str()))
            };
            if let Some((tbl, col)) = resolved_owner {
                snap.serial_sequences.insert(
                    (tbl.to_ascii_lowercase(), col.to_ascii_lowercase()),
                    seq.name.clone(),
                );
            }
        }
        snap
    }

    pub(super) fn constraintdef(&self, oid: i64) -> Option<String> {
        self.constraint_defs.get(&oid).cloned()
    }

    pub(super) fn indexdef(&self, oid: i64) -> Option<String> {
        self.index_defs.get(&oid).cloned()
    }

    pub(super) fn indexdef_col(&self, oid: i64, col_no: usize) -> Option<String> {
        self.index_cols
            .get(&oid)?
            .get(col_no.checked_sub(1)?)
            .cloned()
    }

    pub(super) fn regclass(&self, oid: i64) -> Option<String> {
        self.table_names.get(&oid).cloned()
    }

    fn schema_live(&self, schema: &str) -> bool {
        let lower = schema.to_ascii_lowercase();
        lower == "public"
            || lower == "pg_catalog"
            || lower == "information_schema"
            || self.schemas.iter().any(|s| s.eq_ignore_ascii_case(&lower))
    }

    /// Effective existing schemas in `search_path` order.
    pub(super) fn effective_search_path(&self) -> Vec<String> {
        let mut out = Vec::new();
        for entry in &self.search_path {
            let resolved = if entry == "$user" {
                "rizzdb"
            } else {
                entry.as_str()
            };
            if self.schema_live(resolved) {
                let lower = resolved.to_ascii_lowercase();
                if !out.contains(&lower) {
                    out.push(lower);
                }
            }
        }
        out
    }

    pub(super) fn current_schema(&self) -> Option<String> {
        self.effective_search_path().into_iter().next()
    }

    pub(super) fn current_schemas(&self, include_implicit: bool) -> Vec<String> {
        let mut out = Vec::new();
        if include_implicit {
            out.push("pg_catalog".to_owned());
        }
        for s in self.effective_search_path() {
            if !out.contains(&s) {
                out.push(s);
            }
        }
        out
    }

    pub(super) fn namespace_oid_of(&self, name: &str) -> Option<i64> {
        let lower = name.trim().trim_matches('"').to_ascii_lowercase();
        if self.schema_live(&lower) {
            Some(namespace_oid(&lower))
        } else {
            None
        }
    }

    /// PostgreSQL `pg_table_is_visible(oid)` semantics: `true` iff the relation's schema is in
    /// the effective `search_path` and no earlier schema in `search_path` has a relation with
    /// the same bare name.
    pub(super) fn is_rel_visible(&self, oid: i64) -> bool {
        let Some((rel_schema, bare_name)) = self.rel_schemas.get(&oid) else {
            return true;
        };
        for sch in self.effective_search_path() {
            if sch == *rel_schema {
                return true;
            }
            let shadowed = self
                .rel_schemas
                .values()
                .any(|(s, n)| s == &sch && n == bare_name);
            if shadowed {
                return false;
            }
        }
        false
    }

    /// Parses a PostgreSQL object name string (`"s"."t"`, `s.t`, `"t"`, `t`) into
    /// `(optional_schema, object_name)`.
    fn parse_pg_regname(raw: &str) -> (Option<String>, String) {
        let trimmed = raw.trim();
        let mut parts = Vec::new();
        let mut cur = String::new();
        let mut in_quotes = false;
        let mut was_quoted = false;
        let mut chars = trimmed.chars().peekable();
        while let Some(ch) = chars.next() {
            if in_quotes {
                if ch == '"' {
                    if chars.peek() == Some(&'"') {
                        let _ = chars.next();
                        cur.push('"');
                    } else {
                        in_quotes = false;
                    }
                } else {
                    cur.push(ch);
                }
            } else if ch == '"' {
                in_quotes = true;
                was_quoted = true;
            } else if ch == '.' {
                let piece = if was_quoted {
                    cur.clone()
                } else {
                    cur.trim().to_ascii_lowercase()
                };
                parts.push(piece);
                cur.clear();
                was_quoted = false;
            } else {
                cur.push(ch);
            }
        }
        let last = if was_quoted {
            cur
        } else {
            cur.trim().to_ascii_lowercase()
        };
        parts.push(last);
        if parts.len() >= 2 {
            (Some(parts[0].clone()), parts[1].clone())
        } else {
            (None, parts.into_iter().next().unwrap_or_default())
        }
    }

    /// The OID of the relation `name` (optionally schema-qualified or quoted) names.
    pub(super) fn regclass_oid(&self, name: &str) -> Option<i64> {
        let (schema_opt, bare) = Self::parse_pg_regname(name);
        if let Some(sch) = schema_opt {
            let key = rizzdb_core::make_schema_key(&sch, &bare);
            return self
                .table_names
                .iter()
                .find(|(_, v)| v.eq_ignore_ascii_case(&key))
                .map(|(k, _)| *k);
        }
        for sch in self.effective_search_path() {
            let key = rizzdb_core::make_schema_key(&sch, &bare);
            if let Some((oid, _)) = self
                .table_names
                .iter()
                .find(|(_, v)| v.eq_ignore_ascii_case(&key))
            {
                return Some(*oid);
            }
        }
        None
    }

    /// Resolves a sequence OID (from `'seq'::regclass`) directly to its canonical catalog key.
    pub(super) fn sequence_key_by_oid(&self, oid: i64) -> Option<String> {
        let key = self.table_names.get(&oid)?.to_ascii_lowercase();
        self.seq_keys.contains(&key).then_some(key)
    }

    /// Resolves a sequence name (qualified or via `search_path`) to its canonical catalog key.
    pub(super) fn resolve_sequence_key(&self, raw: &str) -> Option<String> {
        let (schema_opt, bare) = Self::parse_pg_regname(raw);
        if let Some(sch) = schema_opt {
            let key = rizzdb_core::make_schema_key(&sch, &bare).to_ascii_lowercase();
            return self.seq_keys.contains(&key).then_some(key);
        }
        for sch in self.effective_search_path() {
            let key = rizzdb_core::make_schema_key(&sch, &bare).to_ascii_lowercase();
            if self.seq_keys.contains(&key) {
                return Some(key);
            }
        }
        None
    }

    /// Implements `pg_get_serial_sequence(table_name, column_name)`.
    pub(super) fn serial_sequence(&self, table_raw: &str, col_raw: &str) -> Option<String> {
        let (schema_opt, bare) = Self::parse_pg_regname(table_raw);
        let col = col_raw.trim().trim_matches('"').to_ascii_lowercase();
        let try_tbl = |tbl_key: &str| -> Option<String> {
            let seq_key = self
                .serial_sequences
                .get(&(tbl_key.to_ascii_lowercase(), col.clone()))?;
            let (sch, name) = rizzdb_core::split_schema_name(seq_key);
            Some(format!("{sch}.{name}"))
        };
        if let Some(sch) = schema_opt {
            return try_tbl(&rizzdb_core::make_schema_key(&sch, &bare));
        }
        for sch in self.effective_search_path() {
            if let Some(found) = try_tbl(&rizzdb_core::make_schema_key(&sch, &bare)) {
                return Some(found);
            }
        }
        None
    }

    pub(super) fn seq_accessor(&self) -> Option<&rizzdb_txn::SequenceAccessor> {
        self.seq_accessor.as_ref()
    }

    pub(super) fn seq_state(
        &self,
    ) -> &std::sync::Arc<std::sync::Mutex<crate::budget::SessionSeqState>> {
        &self.seq_state
    }
}

/// Overlay [`Reader`] that exposes virtual `pg_catalog.*` and `information_schema.*` views over
/// the wrapped reader's live MVCC snapshot (ADR-0057).
pub(super) struct CatalogReader<'a, R: Reader> {
    inner: &'a R,
}

impl<'a, R: Reader> CatalogReader<'a, R> {
    pub(super) fn new(inner: &'a R) -> Self {
        Self { inner }
    }

    fn pk_constraint_name(&self, def: &TableDef) -> String {
        if let Some(pk_id) = def.primary_key_index
            && let Some(ix) = self
                .inner
                .indexes_of(def.id)
                .into_iter()
                .find(|ix| ix.id == pk_id)
        {
            return ix.name;
        }
        format!("{}_pkey", def.name)
    }

    fn materialize_rows(&self, view: CatalogView) -> Result<Vec<Vec<Value>>> {
        let stmt = self.inner.statement();
        stmt.check_cancel()?;
        let tables = self.inner.live_tables();
        let views = self.inner.live_views();
        let schemas = self.inner.live_schemas();
        let sequences = self.inner.live_sequences();
        Ok(match view {
            CatalogView::PgNamespace => {
                let mut rows = vec![
                    vec![
                        Value::Int64(OID_NS_PG_CATALOG),
                        Value::text("pg_catalog"),
                        Value::Int64(OID_ROLE_RIZZDB),
                        Value::Null,
                    ],
                    vec![
                        Value::Int64(OID_NS_PUBLIC),
                        Value::text("public"),
                        Value::Int64(OID_ROLE_RIZZDB),
                        Value::Null,
                    ],
                    vec![
                        Value::Int64(OID_NS_INFO_SCHEMA),
                        Value::text("information_schema"),
                        Value::Int64(OID_ROLE_RIZZDB),
                        Value::Null,
                    ],
                ];
                for s in &schemas {
                    rows.push(vec![
                        Value::Int64(namespace_oid(s)),
                        Value::text(s),
                        Value::Int64(OID_ROLE_RIZZDB),
                        Value::Null,
                    ]);
                }
                rows
            }
            CatalogView::PgAm => vec![
                vec![
                    Value::Int64(OID_AM_HEAP),
                    Value::text("heap"),
                    Value::text("t"),
                ],
                vec![
                    Value::Int64(OID_AM_BTREE),
                    Value::text("btree"),
                    Value::text("i"),
                ],
            ],
            CatalogView::PgCollation => vec![vec![
                Value::Int64(OID_COLLATION_DEFAULT),
                Value::text("default"),
                Value::Int64(OID_NS_PG_CATALOG),
            ]],
            CatalogView::PgTablespace => vec![
                vec![
                    Value::Int64(OID_TS_DEFAULT),
                    Value::text("pg_default"),
                    Value::Int64(OID_ROLE_RIZZDB),
                ],
                vec![
                    Value::Int64(OID_TS_GLOBAL),
                    Value::text("pg_global"),
                    Value::Int64(OID_ROLE_RIZZDB),
                ],
            ],
            CatalogView::PgRoles => vec![vec![
                Value::Int64(OID_ROLE_RIZZDB),
                Value::text("rizzdb"),
                Value::Bool(true),
                Value::Bool(true),
            ]],
            CatalogView::PgUser => vec![vec![
                Value::text("rizzdb"),
                Value::Int64(OID_ROLE_RIZZDB),
                Value::Bool(true),
            ]],
            CatalogView::PgDatabase => vec![vec![
                Value::Int64(OID_DB_RIZZDB),
                Value::text("rizzdb"),
                Value::Int64(OID_ROLE_RIZZDB),
                Value::Int64(6),
                Value::text("C.UTF-8"),
                Value::text("C.UTF-8"),
                Value::Bool(false),
                Value::Bool(true),
            ]],
            CatalogView::PgType => pg_type_rows(),
            CatalogView::PgClass => {
                let mut rows = Vec::new();
                for def in &tables {
                    stmt.check_cancel()?;
                    let (sch, bare) = rizzdb_core::split_schema_name(&def.name);
                    let ns_oid = namespace_oid(sch);
                    let natts = def.live_columns().count() as i64;
                    let nchecks = def.constraints.checks.len() as i64;
                    let has_fks = !def.constraints.foreign_keys.is_empty()
                        || tables.iter().any(|other| {
                            other
                                .constraints
                                .foreign_keys
                                .iter()
                                .any(|fk| fk.parent_table == def.id)
                        });
                    let est = self.inner.table_rows_estimate(def.id).unwrap_or(0) as f64;
                    // Table entry (`relkind = 'r'`).
                    rows.push(vec![
                        Value::Int64(table_oid(def.id)),
                        Value::text(bare),
                        Value::Int64(ns_oid),
                        Value::Int64(0),
                        Value::Int64(0),
                        Value::Int64(OID_ROLE_RIZZDB),
                        Value::Int64(OID_AM_HEAP),
                        Value::Int64(table_oid(def.id)),
                        Value::Int64(0),
                        Value::Int64(1),
                        Value::float(est),
                        Value::Int64(0),
                        Value::Int64(0),
                        Value::Bool(true),
                        Value::Bool(false),
                        Value::text("p"),
                        Value::text("r"),
                        Value::Int64(natts),
                        Value::Int64(nchecks),
                        Value::Bool(false),
                        Value::Bool(has_fks),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::Bool(true),
                        Value::text("d"),
                        Value::Bool(false),
                        Value::Null,
                        Value::Null,
                    ]);
                    // Index entries (`relkind = 'i'`), including the primary-key index.
                    for ix in self.inner.indexes_of(def.id) {
                        rows.push(pg_class_index_row(
                            sec_index_oid(ix.id),
                            &ix.name,
                            ns_oid,
                            ix.columns().len() as i64,
                            est,
                        ));
                    }
                }
                for (i, vdef) in views.iter().enumerate() {
                    let (sch, bare) = rizzdb_core::split_schema_name(&vdef.name);
                    let oid = view_oid(i);
                    rows.push(vec![
                        Value::Int64(oid),
                        Value::text(bare),
                        Value::Int64(namespace_oid(sch)),
                        Value::Int64(0),
                        Value::Int64(0),
                        Value::Int64(OID_ROLE_RIZZDB),
                        Value::Int64(0),
                        Value::Int64(0),
                        Value::Int64(0),
                        Value::Int64(0),
                        Value::float(0.0),
                        Value::Int64(0),
                        Value::Int64(0),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::text("p"),
                        Value::text("v"),
                        Value::Int64(vdef.columns.len() as i64),
                        Value::Int64(0),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::Bool(true),
                        Value::text("n"),
                        Value::Bool(false),
                        Value::Null,
                        Value::Null,
                    ]);
                }
                for seq in &sequences {
                    let (sch, bare) = rizzdb_core::split_schema_name(&seq.name);
                    let oid = sequence_oid(&seq.name);
                    rows.push(vec![
                        Value::Int64(oid),
                        Value::text(bare),
                        Value::Int64(namespace_oid(sch)),
                        Value::Int64(0),
                        Value::Int64(0),
                        Value::Int64(OID_ROLE_RIZZDB),
                        Value::Int64(0),
                        Value::Int64(0),
                        Value::Int64(0),
                        Value::Int64(1),
                        Value::float(1.0),
                        Value::Int64(0),
                        Value::Int64(0),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::text("p"),
                        Value::text("S"),
                        Value::Int64(3),
                        Value::Int64(0),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::Bool(true),
                        Value::text("n"),
                        Value::Bool(false),
                        Value::Null,
                        Value::Null,
                    ]);
                }
                rows
            }
            CatalogView::PgAttribute => {
                let mut rows = Vec::new();
                for def in &tables {
                    stmt.check_cancel()?;
                    let relid = table_oid(def.id);
                    for (pos, (cid, col)) in def.live_columns().enumerate() {
                        let attnum = (pos as i64) + 1;
                        let identity_code = sequences
                            .iter()
                            .find_map(|seq| {
                                seq.is_owned_by(def.id, cid, &def.name, &col.name)
                                    .then_some(seq.identity?)
                            })
                            .map_or("", rizzdb_core::IdentityKind::pg_code);
                        let has_def = identity_code.is_empty()
                            && (def.constraints.default_exprs.contains_key(&cid)
                                || def.default_of(cid) != &Value::Null);
                        let dt = col.data_type;
                        rows.push(vec![
                            Value::Int64(relid),
                            Value::text(&col.name),
                            Value::Int64(i64::from(dt.pg_oid())),
                            Value::Int64(-1),
                            Value::Int64(i64::from(dt.pg_type_size())),
                            Value::Int64(attnum),
                            Value::Int64(i64::from(dt.is_array())),
                            Value::Int64(-1),
                            Value::Int64(i64::from(dt.pg_typmod())),
                            Value::Bool(dt.pg_byval()),
                            Value::text(dt.pg_storage_code()),
                            Value::text(dt.pg_align_code()),
                            Value::Bool(!col.nullable),
                            Value::Bool(has_def),
                            Value::Bool(false),
                            Value::text(identity_code),
                            Value::text(""),
                            Value::Bool(false),
                            Value::Bool(true),
                            Value::Int64(0),
                            Value::Int64(if dt == DataType::Text {
                                OID_COLLATION_DEFAULT
                            } else {
                                0
                            }),
                        ]);
                    }
                }
                for (i, vdef) in views.iter().enumerate() {
                    let relid = view_oid(i);
                    for (pos, (col_name, dt)) in vdef.columns.iter().enumerate() {
                        let attnum = (pos as i64) + 1;
                        rows.push(vec![
                            Value::Int64(relid),
                            Value::text(col_name),
                            Value::Int64(i64::from(dt.pg_oid())),
                            Value::Int64(-1),
                            Value::Int64(i64::from(dt.pg_type_size())),
                            Value::Int64(attnum),
                            Value::Int64(i64::from(dt.is_array())),
                            Value::Int64(-1),
                            Value::Int64(i64::from(dt.pg_typmod())),
                            Value::Bool(dt.pg_byval()),
                            Value::text(dt.pg_storage_code()),
                            Value::text(dt.pg_align_code()),
                            Value::Bool(false),
                            Value::Bool(false),
                            Value::Bool(false),
                            Value::text(""),
                            Value::text(""),
                            Value::Bool(false),
                            Value::Bool(true),
                            Value::Int64(0),
                            Value::Int64(if *dt == DataType::Text {
                                OID_COLLATION_DEFAULT
                            } else {
                                0
                            }),
                        ]);
                    }
                }
                rows
            }
            CatalogView::PgIndex => {
                let mut rows = Vec::new();
                for def in &tables {
                    stmt.check_cancel()?;
                    let relid = table_oid(def.id);
                    for ix in self.inner.indexes_of(def.id) {
                        let attnums: Vec<i64> =
                            ix.columns().iter().map(|&c| attnum_of(def, c)).collect();
                        rows.push(pg_index_row(
                            sec_index_oid(ix.id),
                            relid,
                            &attnums,
                            ix.is_unique(),
                            ix.is_primary_key_of(def),
                        ));
                    }
                }
                rows
            }
            CatalogView::PgConstraint => {
                let by_id: HashMap<TableId, &TableDef> = tables.iter().map(|t| (t.id, t)).collect();
                let mut rows = Vec::new();
                for def in &tables {
                    stmt.check_cancel()?;
                    let relid = table_oid(def.id);
                    let ns_oid = namespace_oid(rizzdb_core::split_schema_name(&def.name).0);
                    if def.has_primary_key() {
                        let pk_attnums: Vec<i64> =
                            def.primary_key.iter().map(|&c| attnum_of(def, c)).collect();
                        let pk_indid = def.primary_key_index.map_or(0, sec_index_oid);
                        let pk_name = self.pk_constraint_name(def);
                        // PRIMARY KEY constraint (`contype = 'p'`).
                        rows.push(vec![
                            Value::Int64(pk_con_oid(def.id)),
                            Value::text(&pk_name),
                            Value::Int64(ns_oid),
                            Value::text("p"),
                            Value::Bool(false),
                            Value::Bool(false),
                            Value::Bool(true),
                            Value::Int64(relid),
                            Value::Int64(0),
                            Value::Int64(pk_indid),
                            Value::Int64(0),
                            Value::Int64(0),
                            Value::text(" "),
                            Value::text(" "),
                            Value::text(" "),
                            Value::Bool(true),
                            Value::Int64(0),
                            Value::Bool(true),
                            Value::Bool(true),
                            Value::Bool(false),
                            int2_array_val(&pk_attnums),
                            Value::Null,
                            Value::Null,
                        ]);
                    }
                    // UNIQUE constraints backed by secondary unique indexes (`contype = 'u'`).
                    for ix in self.inner.indexes_of(def.id) {
                        if !ix.is_unique() || ix.is_primary_key_of(def) {
                            continue;
                        }
                        let attnums: Vec<i64> =
                            ix.columns().iter().map(|&c| attnum_of(def, c)).collect();
                        rows.push(vec![
                            Value::Int64(uniq_con_oid(ix.id)),
                            Value::text(&ix.name),
                            Value::Int64(ns_oid),
                            Value::text("u"),
                            Value::Bool(false),
                            Value::Bool(false),
                            Value::Bool(true),
                            Value::Int64(relid),
                            Value::Int64(0),
                            Value::Int64(sec_index_oid(ix.id)),
                            Value::Int64(0),
                            Value::Int64(0),
                            Value::text(" "),
                            Value::text(" "),
                            Value::text(" "),
                            Value::Bool(true),
                            Value::Int64(0),
                            Value::Bool(true),
                            Value::Bool(true),
                            Value::Bool(false),
                            int2_array_val(&attnums),
                            Value::Null,
                            Value::Null,
                        ]);
                    }
                    // CHECK constraints (`contype = 'c'`).
                    for (k, chk) in def.constraints.checks.iter().enumerate() {
                        let cname = chk
                            .name
                            .clone()
                            .unwrap_or_else(|| format!("{}_check_{}", def.name, k + 1));
                        rows.push(vec![
                            Value::Int64(check_con_oid(def.id, k)),
                            Value::text(&cname),
                            Value::Int64(ns_oid),
                            Value::text("c"),
                            Value::Bool(false),
                            Value::Bool(false),
                            Value::Bool(true),
                            Value::Int64(relid),
                            Value::Int64(0),
                            Value::Int64(0),
                            Value::Int64(0),
                            Value::Int64(0),
                            Value::text(" "),
                            Value::text(" "),
                            Value::text(" "),
                            Value::Bool(true),
                            Value::Int64(0),
                            Value::Bool(false),
                            Value::Bool(true),
                            Value::Bool(false),
                            Value::Null,
                            Value::Null,
                            Value::text(&chk.expr),
                        ]);
                    }
                    // FOREIGN KEY constraints (`contype = 'f'`).
                    for (k, fk) in def.constraints.foreign_keys.iter().enumerate() {
                        let c_attnums: Vec<i64> =
                            fk.columns.iter().map(|&c| attnum_of(def, c)).collect();
                        let pdef = by_id.get(&fk.parent_table).copied();
                        let p_attnums: Vec<i64> = match pdef {
                            Some(pdef) => fk
                                .parent_columns
                                .iter()
                                .map(|&c| attnum_of(pdef, c))
                                .collect(),
                            None => fk
                                .parent_columns
                                .iter()
                                .map(|c| i64::from(c.get()) + 1)
                                .collect(),
                        };
                        let fk_indid = {
                            let mut target_sorted = fk.parent_columns.clone();
                            target_sorted.sort_unstable();
                            self.inner
                                .indexes_of(fk.parent_table)
                                .into_iter()
                                .find(|ix| {
                                    if !ix.is_unique() {
                                        return false;
                                    }
                                    let mut ix_s = ix.columns().to_vec();
                                    ix_s.sort_unstable();
                                    ix_s == target_sorted
                                })
                                .map_or(0, |ix| sec_index_oid(ix.id))
                        };
                        rows.push(vec![
                            Value::Int64(fk_con_oid(def.id, k)),
                            Value::text(&fk_display_name(def, fk)),
                            Value::Int64(ns_oid),
                            Value::text("f"),
                            Value::Bool(false),
                            Value::Bool(false),
                            Value::Bool(true),
                            Value::Int64(relid),
                            Value::Int64(0),
                            Value::Int64(fk_indid),
                            Value::Int64(0),
                            Value::Int64(table_oid(fk.parent_table)),
                            Value::text(fk_action_code(fk.on_update)),
                            Value::text(fk_action_code(fk.on_delete)),
                            Value::text("s"),
                            Value::Bool(true),
                            Value::Int64(0),
                            Value::Bool(true),
                            Value::Bool(true),
                            Value::Bool(false),
                            int2_array_val(&c_attnums),
                            int2_array_val(&p_attnums),
                            Value::Null,
                        ]);
                    }
                }
                rows
            }
            CatalogView::PgAttrdef => {
                let mut rows = Vec::new();
                for def in &tables {
                    stmt.check_cancel()?;
                    let relid = table_oid(def.id);
                    for (pos, (cid, col)) in def.live_columns().enumerate() {
                        let is_identity = sequences.iter().any(|seq| {
                            seq.identity.is_some()
                                && seq.is_owned_by(def.id, cid, &def.name, &col.name)
                        });
                        if is_identity {
                            continue;
                        }
                        let attnum = (pos as i64) + 1;
                        let expr_sql = if let Some(sql) = def.constraints.default_exprs.get(&cid) {
                            Some(sql.clone())
                        } else {
                            def.default_of(cid).format_text()
                        };
                        if let Some(sql) = expr_sql {
                            rows.push(vec![
                                Value::Int64(attrdef_oid(def.id, attnum)),
                                Value::Int64(relid),
                                Value::Int64(attnum),
                                Value::text(&sql),
                            ]);
                        }
                    }
                }
                rows
            }
            CatalogView::PgTables => tables
                .iter()
                .map(|def| {
                    let (sch, bare) = rizzdb_core::split_schema_name(&def.name);
                    vec![
                        Value::text(sch),
                        Value::text(bare),
                        Value::text("rizzdb"),
                        Value::Null,
                        Value::Bool(true),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::Bool(false),
                    ]
                })
                .collect(),
            CatalogView::PgIndexes => {
                let mut rows = Vec::new();
                for def in &tables {
                    stmt.check_cancel()?;
                    let (sch, bare) = rizzdb_core::split_schema_name(&def.name);
                    for ix in self.inner.indexes_of(def.id) {
                        rows.push(vec![
                            Value::text(sch),
                            Value::text(bare),
                            Value::text(&ix.name),
                            Value::Null,
                            Value::text(&format_sec_indexdef(def, &ix)),
                        ]);
                    }
                }
                rows
            }
            CatalogView::PgSettings => vec![
                vec![
                    Value::text("server_version"),
                    Value::text("19.0 (RizzDB)"),
                    Value::Null,
                    Value::text("Preset Options"),
                    Value::text("Shows the server version."),
                ],
                vec![
                    Value::text("server_version_num"),
                    Value::text("190000"),
                    Value::Null,
                    Value::text("Preset Options"),
                    Value::text("Shows the server version as an integer."),
                ],
                vec![
                    Value::text("server_encoding"),
                    Value::text("UTF8"),
                    Value::Null,
                    Value::text("Preset Options"),
                    Value::text("Sets the server (database) character set encoding."),
                ],
                vec![
                    Value::text("client_encoding"),
                    Value::text("UTF8"),
                    Value::Null,
                    Value::text("Client Connection Defaults / Locale and Formatting"),
                    Value::text("Sets the client's character set encoding."),
                ],
                vec![
                    Value::text("standard_conforming_strings"),
                    Value::text("on"),
                    Value::Null,
                    Value::text(
                        "Version and Platform Compatibility / Previous PostgreSQL Versions",
                    ),
                    Value::text("Causes '...' strings to treat backslashes literally."),
                ],
                vec![
                    Value::text("TimeZone"),
                    Value::text("UTC"),
                    Value::Null,
                    Value::text("Client Connection Defaults / Locale and Formatting"),
                    Value::text("Sets the time zone for displaying and interpreting time stamps."),
                ],
                vec![
                    Value::text("search_path"),
                    Value::text("\"$user\", public"),
                    Value::Null,
                    Value::text("Client Connection Defaults / Statement Behavior"),
                    Value::text(
                        "Sets the schema search order for names that are not schema-qualified.",
                    ),
                ],
            ],
            CatalogView::InfoSchemata => {
                let mut rows = vec![
                    vec![
                        Value::text("rizzdb"),
                        Value::text("public"),
                        Value::text("rizzdb"),
                    ],
                    vec![
                        Value::text("rizzdb"),
                        Value::text("pg_catalog"),
                        Value::text("rizzdb"),
                    ],
                    vec![
                        Value::text("rizzdb"),
                        Value::text("information_schema"),
                        Value::text("rizzdb"),
                    ],
                ];
                for s in &schemas {
                    rows.push(vec![
                        Value::text("rizzdb"),
                        Value::text(s),
                        Value::text("rizzdb"),
                    ]);
                }
                rows
            }
            CatalogView::InfoTables => {
                let mut rows: Vec<Vec<Value>> = tables
                    .iter()
                    .map(|def| {
                        let (sch, bare) = rizzdb_core::split_schema_name(&def.name);
                        vec![
                            Value::text("rizzdb"),
                            Value::text(sch),
                            Value::text(bare),
                            Value::text("BASE TABLE"),
                        ]
                    })
                    .collect();
                for vdef in &views {
                    let (sch, bare) = rizzdb_core::split_schema_name(&vdef.name);
                    rows.push(vec![
                        Value::text("rizzdb"),
                        Value::text(sch),
                        Value::text(bare),
                        Value::text("VIEW"),
                    ]);
                }
                rows
            }
            CatalogView::InfoColumns => {
                let mut rows = Vec::new();
                for def in &tables {
                    stmt.check_cancel()?;
                    let (sch, bare) = rizzdb_core::split_schema_name(&def.name);
                    for (pos, (cid, col)) in def.live_columns().enumerate() {
                        let is_identity = sequences.iter().any(|seq| {
                            seq.identity.is_some()
                                && seq.is_owned_by(def.id, cid, &def.name, &col.name)
                        });
                        let col_default = if is_identity {
                            Value::Null
                        } else if let Some(sql) = def.constraints.default_exprs.get(&cid) {
                            Value::text(sql)
                        } else {
                            def.default_of(cid)
                                .format_text()
                                .map_or(Value::Null, |s| Value::text(&s))
                        };
                        let bound = def.constraints.type_bounds.get(&cid).copied();
                        let (data_type_str, char_max_len, (num_prec, num_scale), udt_name) =
                            match bound {
                                Some(rizzdb_core::ColumnTypeBound::Varchar(n)) => (
                                    "character varying",
                                    Value::Int64(i64::from(n)),
                                    (None, None),
                                    "varchar",
                                ),
                                Some(rizzdb_core::ColumnTypeBound::Char(n)) => (
                                    "character",
                                    Value::Int64(i64::from(n)),
                                    (None, None),
                                    "bpchar",
                                ),
                                None => (
                                    col.data_type.pg_info_schema_type(),
                                    Value::Null,
                                    col.data_type.pg_numeric_precision_scale(),
                                    col.data_type.pg_type_name(),
                                ),
                            };
                        rows.push(vec![
                            Value::text("rizzdb"),
                            Value::text(sch),
                            Value::text(bare),
                            Value::text(&col.name),
                            Value::Int64((pos as i64) + 1),
                            col_default,
                            Value::text(if col.nullable { "YES" } else { "NO" }),
                            Value::text(data_type_str),
                            char_max_len,
                            num_prec.map_or(Value::Null, Value::Int64),
                            num_scale.map_or(Value::Null, Value::Int64),
                            Value::text("rizzdb"),
                            Value::text("pg_catalog"),
                            Value::text(udt_name),
                            Value::text(if is_identity { "YES" } else { "NO" }),
                            Value::text("NEVER"),
                        ]);
                    }
                }
                for vdef in &views {
                    let (sch, bare) = rizzdb_core::split_schema_name(&vdef.name);
                    for (pos, (col_name, dt)) in vdef.columns.iter().enumerate() {
                        let (num_prec, num_scale) = dt.pg_numeric_precision_scale();
                        rows.push(vec![
                            Value::text("rizzdb"),
                            Value::text(sch),
                            Value::text(bare),
                            Value::text(col_name),
                            Value::Int64((pos as i64) + 1),
                            Value::Null,
                            Value::text("YES"),
                            Value::text(dt.pg_info_schema_type()),
                            Value::Null,
                            num_prec.map_or(Value::Null, Value::Int64),
                            num_scale.map_or(Value::Null, Value::Int64),
                            Value::text("rizzdb"),
                            Value::text("pg_catalog"),
                            Value::text(dt.pg_type_name()),
                            Value::text("NO"),
                            Value::text("NEVER"),
                        ]);
                    }
                }
                rows
            }
            CatalogView::InfoTableConstraints => {
                let mut rows = Vec::new();
                for def in &tables {
                    stmt.check_cancel()?;
                    let (sch, bare) = rizzdb_core::split_schema_name(&def.name);
                    if def.has_primary_key() {
                        let pk_name = self.pk_constraint_name(def);
                        rows.push(vec![
                            Value::text("rizzdb"),
                            Value::text(sch),
                            Value::text(&pk_name),
                            Value::text("rizzdb"),
                            Value::text(sch),
                            Value::text(bare),
                            Value::text("PRIMARY KEY"),
                            Value::text("NO"),
                            Value::text("NO"),
                            Value::text("YES"),
                        ]);
                    }
                    for ix in self.inner.indexes_of(def.id) {
                        if !ix.is_unique() || ix.is_primary_key_of(def) {
                            continue;
                        }
                        rows.push(vec![
                            Value::text("rizzdb"),
                            Value::text(sch),
                            Value::text(&ix.name),
                            Value::text("rizzdb"),
                            Value::text(sch),
                            Value::text(bare),
                            Value::text("UNIQUE"),
                            Value::text("NO"),
                            Value::text("NO"),
                            Value::text("YES"),
                        ]);
                    }
                    for (k, chk) in def.constraints.checks.iter().enumerate() {
                        let cname = chk
                            .name
                            .clone()
                            .unwrap_or_else(|| format!("{bare}_check_{}", k + 1));
                        rows.push(vec![
                            Value::text("rizzdb"),
                            Value::text(sch),
                            Value::text(&cname),
                            Value::text("rizzdb"),
                            Value::text(sch),
                            Value::text(bare),
                            Value::text("CHECK"),
                            Value::text("NO"),
                            Value::text("NO"),
                            Value::text("YES"),
                        ]);
                    }
                    for fk in &def.constraints.foreign_keys {
                        rows.push(vec![
                            Value::text("rizzdb"),
                            Value::text(sch),
                            Value::text(&fk_display_name(def, fk)),
                            Value::text("rizzdb"),
                            Value::text(sch),
                            Value::text(bare),
                            Value::text("FOREIGN KEY"),
                            Value::text("NO"),
                            Value::text("NO"),
                            Value::text("YES"),
                        ]);
                    }
                }
                rows
            }
            CatalogView::InfoKeyColumnUsage => {
                let mut rows = Vec::new();
                for def in &tables {
                    stmt.check_cancel()?;
                    let (sch, bare) = rizzdb_core::split_schema_name(&def.name);
                    let pk_name = self.pk_constraint_name(def);
                    for (pos, &cid) in def.primary_key.iter().enumerate() {
                        rows.push(vec![
                            Value::text("rizzdb"),
                            Value::text(sch),
                            Value::text(&pk_name),
                            Value::text("rizzdb"),
                            Value::text(sch),
                            Value::text(bare),
                            Value::text(&def.columns[cid.index()].name),
                            Value::Int64((pos as i64) + 1),
                            Value::Null,
                        ]);
                    }
                    for ix in self.inner.indexes_of(def.id) {
                        if !ix.is_unique() || ix.is_primary_key_of(def) {
                            continue;
                        }
                        for (pos, &cid) in ix.columns().iter().enumerate() {
                            rows.push(vec![
                                Value::text("rizzdb"),
                                Value::text(sch),
                                Value::text(&ix.name),
                                Value::text("rizzdb"),
                                Value::text(sch),
                                Value::text(bare),
                                Value::text(&def.columns[cid.index()].name),
                                Value::Int64((pos as i64) + 1),
                                Value::Null,
                            ]);
                        }
                    }
                    for fk in &def.constraints.foreign_keys {
                        let fk_name = fk_display_name(def, fk);
                        for (pos, &cid) in fk.columns.iter().enumerate() {
                            rows.push(vec![
                                Value::text("rizzdb"),
                                Value::text(sch),
                                Value::text(&fk_name),
                                Value::text("rizzdb"),
                                Value::text(sch),
                                Value::text(bare),
                                Value::text(&def.columns[cid.index()].name),
                                Value::Int64((pos as i64) + 1),
                                Value::Int64((pos as i64) + 1),
                            ]);
                        }
                    }
                }
                rows
            }
            CatalogView::InfoReferentialConstraints => {
                let by_id: HashMap<TableId, &TableDef> = tables.iter().map(|t| (t.id, t)).collect();
                let mut rows = Vec::new();
                for def in &tables {
                    stmt.check_cancel()?;
                    let (sch, _) = rizzdb_core::split_schema_name(&def.name);
                    for fk in &def.constraints.foreign_keys {
                        let mut target_sorted = fk.parent_columns.clone();
                        target_sorted.sort_unstable();
                        let pdef = by_id.get(&fk.parent_table).copied();
                        let parent_sch = pdef
                            .map(|p| rizzdb_core::split_schema_name(&p.name).0)
                            .unwrap_or("public");
                        let matches_pk = pdef.is_some_and(|p| {
                            if !p.has_primary_key() {
                                return false;
                            }
                            let mut pk_s = p.primary_key.clone();
                            pk_s.sort_unstable();
                            pk_s == target_sorted
                        });
                        let parent_con = if matches_pk {
                            pdef.map(|p| self.pk_constraint_name(p))
                                .unwrap_or_else(|| "unknown_pkey".to_owned())
                        } else {
                            self.inner
                                .indexes_of(fk.parent_table)
                                .into_iter()
                                .find(|ix| {
                                    if !ix.is_unique() {
                                        return false;
                                    }
                                    let mut ix_s = ix.columns().to_vec();
                                    ix_s.sort_unstable();
                                    ix_s == target_sorted
                                })
                                .map(|ix| ix.name)
                                .or_else(|| pdef.map(|p| self.pk_constraint_name(p)))
                                .unwrap_or_else(|| "unknown_pkey".to_owned())
                        };
                        rows.push(vec![
                            Value::text("rizzdb"),
                            Value::text(sch),
                            Value::text(&fk_display_name(def, fk)),
                            Value::text("rizzdb"),
                            Value::text(parent_sch),
                            Value::text(&parent_con),
                            Value::text("SIMPLE"),
                            Value::text(fk_action_rule(fk.on_update)),
                            Value::text(fk_action_rule(fk.on_delete)),
                        ]);
                    }
                }
                rows
            }
            CatalogView::InfoCheckConstraints => {
                let mut rows = Vec::new();
                for def in &tables {
                    stmt.check_cancel()?;
                    let (sch, bare) = rizzdb_core::split_schema_name(&def.name);
                    for (k, chk) in def.constraints.checks.iter().enumerate() {
                        let cname = chk
                            .name
                            .clone()
                            .unwrap_or_else(|| format!("{bare}_check_{}", k + 1));
                        rows.push(vec![
                            Value::text("rizzdb"),
                            Value::text(sch),
                            Value::text(&cname),
                            Value::text(&chk.expr),
                        ]);
                    }
                }
                rows
            }
            CatalogView::PgViews => views
                .iter()
                .map(|vdef| {
                    let (sch, bare) = rizzdb_core::split_schema_name(&vdef.name);
                    vec![
                        Value::text(sch),
                        Value::text(bare),
                        Value::text("rizzdb"),
                        Value::text(&vdef.sql),
                    ]
                })
                .collect(),
            CatalogView::InfoViews => views
                .iter()
                .map(|vdef| {
                    let (sch, bare) = rizzdb_core::split_schema_name(&vdef.name);
                    vec![
                        Value::text("rizzdb"),
                        Value::text(sch),
                        Value::text(bare),
                        Value::text(&vdef.sql),
                    ]
                })
                .collect(),
            CatalogView::PgSequences => sequences
                .iter()
                .map(|seq| {
                    let (sch, bare) = rizzdb_core::split_schema_name(&seq.name);
                    vec![
                        Value::text(sch),
                        Value::text(bare),
                        Value::text("rizzdb"),
                        Value::text(seq.data_type.pg_info_schema_type()),
                        Value::Int64(seq.start_value),
                        Value::Int64(seq.min_value),
                        Value::Int64(seq.max_value),
                        Value::Int64(seq.increment),
                        Value::Bool(seq.cycle),
                        Value::Int64(seq.cache),
                        if seq.is_called {
                            Value::Int64(seq.last_value)
                        } else {
                            Value::Null
                        },
                    ]
                })
                .collect(),
            CatalogView::PgSequence => sequences
                .iter()
                .map(|seq| {
                    vec![
                        Value::Int64(sequence_oid(&seq.name)),
                        Value::Int64(i64::from(seq.data_type.pg_oid())),
                        Value::Int64(seq.start_value),
                        Value::Int64(seq.increment),
                        Value::Int64(seq.max_value),
                        Value::Int64(seq.min_value),
                        Value::Int64(seq.cache),
                        Value::Bool(seq.cycle),
                    ]
                })
                .collect(),
            CatalogView::PgDescription
            | CatalogView::PgInherits
            | CatalogView::PgRules
            | CatalogView::PgTrigger
            | CatalogView::PgEnum
            | CatalogView::PgMatviews
            | CatalogView::PgPolicy
            | CatalogView::PgStatisticExt
            | CatalogView::PgPublication
            | CatalogView::PgPublicationRel
            | CatalogView::PgPublicationNamespace
            | CatalogView::PgOpclass => Vec::new(),
        })
    }

    pub(super) fn materialize_batch(
        &self,
        view: CatalogView,
        columns: &[ColumnId],
    ) -> Result<Batch> {
        let stmt = self.inner.statement();
        let schema = view.schema_cols();
        let rows = self.materialize_rows(view)?;
        let row_ids: Vec<RowId> = (0..rows.len() as u64).map(RowId::new).collect();
        let mut cols: Vec<Column> = columns
            .iter()
            .map(|c| Column::with_capacity(schema[c.index()].1, rows.len()))
            .collect();
        for (idx, row) in rows.iter().enumerate() {
            if idx.is_multiple_of(256) {
                stmt.check_cancel()?;
            }
            for (dst, &cid) in cols.iter_mut().zip(columns) {
                dst.push(&row[cid.index()]);
            }
        }
        Ok(Batch {
            row_ids,
            columns: cols,
        })
    }
}

fn pg_class_index_row(
    oid: i64,
    name: &str,
    relnamespace: i64,
    natts: i64,
    tuples: f64,
) -> Vec<Value> {
    vec![
        Value::Int64(oid),
        Value::text(name),
        Value::Int64(relnamespace),
        Value::Int64(0),
        Value::Int64(0),
        Value::Int64(OID_ROLE_RIZZDB),
        Value::Int64(OID_AM_BTREE),
        Value::Int64(oid),
        Value::Int64(0),
        Value::Int64(1),
        Value::float(tuples),
        Value::Int64(0),
        Value::Int64(0),
        Value::Bool(false),
        Value::Bool(false),
        Value::text("p"),
        Value::text("i"),
        Value::Int64(natts),
        Value::Int64(0),
        Value::Bool(false),
        Value::Bool(false),
        Value::Bool(false),
        Value::Bool(false),
        Value::Bool(false),
        Value::Bool(true),
        Value::text("n"),
        Value::Bool(false),
        Value::Null,
        Value::Null,
    ]
}

fn pg_index_row(
    indexrelid: i64,
    indrelid: i64,
    attnums: &[i64],
    is_unique: bool,
    is_primary: bool,
) -> Vec<Value> {
    let n = attnums.len() as i64;
    let zeros = vec![0i64; attnums.len()];
    vec![
        Value::Int64(indexrelid),
        Value::Int64(indrelid),
        Value::Int64(n),
        Value::Int64(n),
        Value::Bool(is_unique),
        Value::Bool(false),
        Value::Bool(is_primary),
        Value::Bool(false),
        Value::Bool(true),
        Value::Bool(false),
        Value::Bool(true),
        Value::Bool(false),
        Value::Bool(true),
        Value::Bool(true),
        Value::Bool(false),
        int2_vector_val(attnums),
        int64_vector_val(&zeros),
        int64_vector_val(&zeros),
        Value::text(
            &zeros
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(" "),
        ),
        Value::Null,
        Value::Null,
    ]
}

fn pg_type_rows() -> Vec<Vec<Value>> {
    // (oid, typname, typlen, typbyval, typcategory, typelem, typarray)
    let types: &[(i64, &str, i64, bool, &str, i64, i64)] = &[
        (16, "bool", 1, true, "B", 0, 1000),
        (17, "bytea", -1, false, "U", 0, 1001),
        (19, "name", 64, false, "S", 0, 1003),
        (20, "int8", 8, true, "N", 0, 1016),
        (21, "int2", 2, true, "N", 0, 1005),
        (23, "int4", 4, true, "N", 0, 1007),
        (25, "text", -1, false, "S", 0, 1009),
        (26, "oid", 4, true, "N", 0, 1028),
        (114, "json", -1, false, "U", 0, 199),
        (700, "float4", 4, true, "N", 0, 1021),
        (701, "float8", 8, true, "N", 0, 1022),
        (1042, "bpchar", -1, false, "S", 0, 1014),
        (1043, "varchar", -1, false, "S", 0, 1015),
        (1082, "date", 4, true, "D", 0, 1182),
        (1114, "timestamp", 8, true, "D", 0, 1115),
        (1184, "timestamptz", 8, true, "D", 0, 1185),
        (1700, "numeric", -1, false, "N", 0, 1231),
        (2205, "regclass", 4, true, "N", 0, 2210),
        (2206, "regtype", 4, true, "N", 0, 2211),
        (2950, "uuid", 16, false, "U", 0, 2951),
        (3802, "jsonb", -1, false, "U", 0, 3807),
        // Standard array types (`typcategory = 'A'`, `typelem` pointing to base OID).
        (199, "_json", -1, false, "A", 114, 0),
        (1000, "_bool", -1, false, "A", 16, 0),
        (1001, "_bytea", -1, false, "A", 17, 0),
        (1005, "_int2", -1, false, "A", 21, 0),
        (1007, "_int4", -1, false, "A", 23, 0),
        (1009, "_text", -1, false, "A", 25, 0),
        (1014, "_bpchar", -1, false, "A", 1042, 0),
        (1015, "_varchar", -1, false, "A", 1043, 0),
        (1016, "_int8", -1, false, "A", 20, 0),
        (1021, "_float4", -1, false, "A", 700, 0),
        (1022, "_float8", -1, false, "A", 701, 0),
        (1028, "_oid", -1, false, "A", 26, 0),
        (1115, "_timestamp", -1, false, "A", 1114, 0),
        (1182, "_date", -1, false, "A", 1082, 0),
        (1185, "_timestamptz", -1, false, "A", 1184, 0),
        (1231, "_numeric", -1, false, "A", 1700, 0),
        (2951, "_uuid", -1, false, "A", 2950, 0),
        (3807, "_jsonb", -1, false, "A", 3802, 0),
    ];
    types
        .iter()
        .map(|&(oid, name, typlen, byval, cat, typelem, typarray)| {
            vec![
                Value::Int64(oid),
                Value::text(name),
                Value::Int64(OID_NS_PG_CATALOG),
                Value::Int64(OID_ROLE_RIZZDB),
                Value::Int64(typlen),
                Value::Bool(byval),
                Value::text("b"),
                Value::text(cat),
                Value::Bool(false),
                Value::Bool(true),
                Value::text(","),
                Value::Int64(0),
                Value::Int64(typelem),
                Value::Int64(typarray),
                Value::Int64(0),
                Value::Int64(-1),
                Value::Bool(false),
                Value::Int64(
                    if matches!(oid, 19 | 25 | 1042 | 1043 | 1009 | 1014 | 1015) {
                        OID_COLLATION_DEFAULT
                    } else {
                        0
                    },
                ),
                Value::Null,
            ]
        })
        .collect()
}

impl<R: Reader> Reader for CatalogReader<'_, R> {
    fn as_txn(&self) -> Option<&rizzdb_txn::Txn<'_>> {
        self.inner.as_txn()
    }
    fn table_id(&self, name: &str) -> Result<TableId> {
        match self.resolve_relation(name)? {
            rizzdb_sql::ResolvedRelation::Table { id, .. } => Ok(id),
            rizzdb_sql::ResolvedRelation::View { .. } => {
                Err(rizzdb_core::Error::UnknownTableName {
                    name: name.to_owned(),
                })
            }
        }
    }

    fn table_def(&self, t: TableId) -> Result<std::sync::Arc<TableDef>> {
        if let Some(view) = CatalogView::from_table_id(t) {
            return Ok(std::sync::Arc::new(view.table_def()));
        }
        self.inner.table_def(t)
    }

    fn live_tables(&self) -> Vec<TableDef> {
        self.inner.live_tables()
    }

    fn resolve_relation(&self, name: &str) -> Result<rizzdb_sql::ResolvedRelation> {
        let map_obj =
            |obj: rizzdb_txn::ResolvedCatalogObject| -> Result<rizzdb_sql::ResolvedRelation> {
                match obj {
                    rizzdb_txn::ResolvedCatalogObject::Table { id, schema } => {
                        Ok(rizzdb_sql::ResolvedRelation::Table { id, schema })
                    }
                    rizzdb_txn::ResolvedCatalogObject::View { def, schema } => {
                        Ok(rizzdb_sql::ResolvedRelation::View { def, schema })
                    }
                    rizzdb_txn::ResolvedCatalogObject::Sequence { .. } => {
                        Err(rizzdb_core::Error::InvalidQuery {
                            message: format!("cannot query sequence {name:?} as a table"),
                        })
                    }
                }
            };
        if name.contains('.') {
            if let Some(view) = CatalogView::from_name(name) {
                return Ok(rizzdb_sql::ResolvedRelation::Table {
                    id: view.table_id(),
                    schema: view.schema_name().to_owned(),
                });
            }
            if let Some(txn) = self.inner.as_txn() {
                if let Some(obj) = txn.resolve_catalog_object(name, &[]) {
                    return map_obj(obj);
                }
                return Err(rizzdb_core::Error::UnknownTableName {
                    name: name.to_owned(),
                });
            }
            if let Ok(id) = self.inner.table_id(name) {
                let def = self.inner.table_def(id)?;
                let (schema, _) = rizzdb_core::split_schema_name(&def.name);
                return Ok(rizzdb_sql::ResolvedRelation::Table {
                    id,
                    schema: schema.to_owned(),
                });
            }
            if let Some(def) = self.inner.view_def(name) {
                let schema = rizzdb_core::split_schema_name(&def.name).0.to_owned();
                return Ok(rizzdb_sql::ResolvedRelation::View { def, schema });
            }
            return Err(rizzdb_core::Error::UnknownTableName {
                name: name.to_owned(),
            });
        }
        let shared = self.inner.statement();
        let search_path = crate::Statement::of(&shared)
            .map(|s| s.search_path().to_vec())
            .unwrap_or_else(|| vec!["public".to_owned()]);
        for entry in &search_path {
            let sch = if entry == "$user" {
                "rizzdb"
            } else {
                entry.as_str()
            };
            if sch.eq_ignore_ascii_case("pg_catalog") {
                if let Some(view) = CatalogView::from_name(name) {
                    return Ok(rizzdb_sql::ResolvedRelation::Table {
                        id: view.table_id(),
                        schema: view.schema_name().to_owned(),
                    });
                }
                continue;
            }
            if !self.inner.schema_exists(sch) {
                continue;
            }
            if let Some(txn) = self.inner.as_txn() {
                if let Some(obj) = txn.resolve_catalog_object_in_schema(sch, name) {
                    return map_obj(obj);
                }
                continue;
            }
            let key = rizzdb_core::make_schema_key(sch, name);
            if let Ok(id) = self.inner.table_id(&key) {
                return Ok(rizzdb_sql::ResolvedRelation::Table {
                    id,
                    schema: sch.to_ascii_lowercase(),
                });
            }
            if let Some(def) = self.inner.view_def(&key) {
                return Ok(rizzdb_sql::ResolvedRelation::View {
                    def,
                    schema: sch.to_ascii_lowercase(),
                });
            }
        }
        if let Some(view) = CatalogView::from_name(name) {
            return Ok(rizzdb_sql::ResolvedRelation::Table {
                id: view.table_id(),
                schema: view.schema_name().to_owned(),
            });
        }
        Err(rizzdb_core::Error::UnknownTableName {
            name: name.to_owned(),
        })
    }

    fn resolve_sequence(&self, name: &str) -> Option<(String, String)> {
        let txn = self.inner.as_txn()?;
        let shared = self.inner.statement();
        let search_path = crate::Statement::of(&shared)
            .map(|s| s.search_path().to_vec())
            .unwrap_or_else(|| vec!["public".to_owned()]);
        if name.contains('.') {
            if let Some(rizzdb_txn::ResolvedCatalogObject::Sequence {
                name: seq_name,
                schema,
            }) = txn.resolve_catalog_object(name, &[])
            {
                let (_, bare) = rizzdb_core::split_schema_name(&seq_name);
                return Some((schema, bare.to_owned()));
            }
            return None;
        }
        for entry in &search_path {
            let sch = if entry == "$user" {
                "rizzdb"
            } else {
                entry.as_str()
            };
            if !self.inner.schema_exists(sch) {
                continue;
            }
            if let Some(rizzdb_txn::ResolvedCatalogObject::Sequence {
                name: seq_name,
                schema,
            }) = txn.resolve_catalog_object_in_schema(sch, name)
            {
                let (_, bare) = rizzdb_core::split_schema_name(&seq_name);
                return Some((schema, bare.to_owned()));
            }
        }
        None
    }

    fn view_def(&self, name: &str) -> Option<std::sync::Arc<rizzdb_core::ViewDef>> {
        if name.contains('.') {
            return self.inner.view_def(name);
        }
        let shared = self.inner.statement();
        let search_path = crate::Statement::of(&shared)
            .map(|s| s.search_path().to_vec())
            .unwrap_or_else(|| vec!["public".to_owned()]);
        for entry in &search_path {
            let sch = if entry == "$user" {
                "rizzdb"
            } else {
                entry.as_str()
            };
            if !self.inner.schema_exists(sch) {
                continue;
            }
            let key = rizzdb_core::make_schema_key(sch, name);
            if let Some(v) = self.inner.view_def(&key) {
                return Some(v);
            }
        }
        None
    }

    fn live_views(&self) -> Vec<std::sync::Arc<rizzdb_core::ViewDef>> {
        self.inner.live_views()
    }

    fn schema_exists(&self, name: &str) -> bool {
        self.inner.schema_exists(name)
    }

    fn live_schemas(&self) -> Vec<String> {
        self.inner.live_schemas()
    }

    fn sequence_def(&self, name: &str) -> Option<std::sync::Arc<rizzdb_core::SequenceDef>> {
        self.inner.sequence_def(name)
    }

    fn live_sequences(&self) -> Vec<std::sync::Arc<rizzdb_core::SequenceDef>> {
        self.inner.live_sequences()
    }

    fn indexes_of(&self, t: TableId) -> Vec<IndexDef> {
        if CatalogView::from_table_id(t).is_some() {
            return Vec::new();
        }
        self.inner.indexes_of(t)
    }

    fn scan(&self, t: TableId) -> Result<Vec<(RowId, Row)>> {
        if let Some(view) = CatalogView::from_table_id(t) {
            let rows = self
                .materialize_rows(view)?
                .into_iter()
                .enumerate()
                .map(|(i, vals)| (RowId::new(i as u64), Row::new(vals)))
                .collect();
            return Ok(rows);
        }
        self.inner.scan(t)
    }

    fn get_by_pk(&self, t: TableId, key: &[Value]) -> Result<Option<(RowId, Row)>> {
        if CatalogView::from_table_id(t).is_some() {
            return Ok(None);
        }
        self.inner.get_by_pk(t, key)
    }

    fn get_by_pk_projected(
        &self,
        t: TableId,
        key: &[Value],
        columns: &[ColumnId],
    ) -> Result<Option<(RowId, Vec<Value>)>> {
        if CatalogView::from_table_id(t).is_some() {
            return Ok(None);
        }
        self.inner.get_by_pk_projected(t, key, columns)
    }

    fn get_many_by_pk_projected(
        &self,
        t: TableId,
        keys: &[Value],
        columns: &[ColumnId],
    ) -> Result<Vec<Option<rizzdb_txn::ProjectedRow>>> {
        if CatalogView::from_table_id(t).is_some() {
            return Ok(vec![None; keys.len()]);
        }
        self.inner.get_many_by_pk_projected(t, keys, columns)
    }

    fn get_many_by_pk_batch(
        &self,
        t: TableId,
        keys: &[Value],
        columns: &[ColumnId],
    ) -> Result<Batch> {
        if let Some(view) = CatalogView::from_table_id(t) {
            let schema = view.schema_cols();
            return Ok(Batch {
                row_ids: Vec::new(),
                columns: columns
                    .iter()
                    .map(|c| Column::empty(schema[c.index()].1))
                    .collect(),
            });
        }
        self.inner.get_many_by_pk_batch(t, keys, columns)
    }

    fn scan_range(&self, t: TableId, range: &KeyRange) -> Result<Vec<(RowId, Row)>> {
        if CatalogView::from_table_id(t).is_some() {
            return Ok(Vec::new());
        }
        // whole-read: forwards the trait call to the wrapped reader.
        self.inner.scan_range(t, range)
    }

    fn scan_range_chunks(
        &self,
        t: TableId,
        range: &KeyRange,
        limit_hint: Option<usize>,
        on_chunk: &mut dyn FnMut(Vec<(RowId, Row)>) -> Result<bool>,
    ) -> Result<()> {
        if CatalogView::from_table_id(t).is_some() {
            return Ok(());
        }
        self.inner.scan_range_chunks(t, range, limit_hint, on_chunk)
    }

    fn scan_range_columns(
        &self,
        t: TableId,
        range: &KeyRange,
        columns: &[ColumnId],
    ) -> Result<Option<Batch>> {
        if CatalogView::from_table_id(t).is_some() {
            return Ok(None);
        }
        // whole-read: forwards the trait call to the wrapped reader.
        self.inner.scan_range_columns(t, range, columns)
    }

    fn supports_index_extremes(&self, t: TableId) -> bool {
        if CatalogView::from_table_id(t).is_some() {
            return false;
        }
        self.inner.supports_index_extremes(t)
    }

    fn index_extreme(
        &self,
        i: IndexId,
        range: &KeyRange,
        reverse: bool,
    ) -> Result<Option<Vec<Value>>> {
        self.inner.index_extreme(i, range, reverse)
    }

    fn index_range_count(&self, i: IndexId, range: &KeyRange) -> Result<u64> {
        self.inner.index_range_count(i, range)
    }

    fn index_range_keep(
        &self,
        i: IndexId,
        range: &KeyRange,
        keep: &rizzdb_txn::IndexKeep,
    ) -> Result<Vec<(RowId, Row)>> {
        self.inner.index_range_keep(i, range, keep)
    }

    fn ordered_range_estimate(&self, i: IndexId, range: &KeyRange) -> Option<u64> {
        self.inner.ordered_range_estimate(i, range)
    }

    fn table_rows_estimate(&self, t: TableId) -> Option<u64> {
        if CatalogView::from_table_id(t).is_some() {
            return Some(16);
        }
        self.inner.table_rows_estimate(t)
    }

    fn index_range_keep_columns(
        &self,
        t: TableId,
        i: IndexId,
        range: &KeyRange,
        keep: &rizzdb_txn::IndexKeep,
        columns: &[ColumnId],
    ) -> Result<Batch> {
        self.inner
            // whole-read: forwards the trait call to the wrapped reader.
            .index_range_keep_columns(t, i, range, keep, columns)
    }

    fn index_range_filter_limit(
        &self,
        i: IndexId,
        range: &KeyRange,
        desc: bool,
        limit: usize,
        tie: &std::ops::Range<usize>,
        prefilter: Option<&rizzdb_txn::BitmapScan>,
        predicate_columns: &[ColumnId],
        predicate: &mut dyn FnMut(&Row) -> bool,
    ) -> Result<Vec<(RowId, Row)>> {
        self.inner.index_range_filter_limit(
            i,
            range,
            desc,
            limit,
            tie,
            prefilter,
            predicate_columns,
            predicate,
        )
    }

    fn index_range_filter_limit_columns(
        &self,
        t: TableId,
        i: IndexId,
        range: &KeyRange,
        desc: bool,
        limit: usize,
        tie: &std::ops::Range<usize>,
        prefilter: Option<&rizzdb_txn::BitmapScan>,
        prefilter_exact: bool,
        predicate_columns: &[ColumnId],
        columns: &[ColumnId],
        predicate: &mut dyn FnMut(&Row) -> bool,
    ) -> Result<Batch> {
        self.inner.index_range_filter_limit_columns(
            t,
            i,
            range,
            desc,
            limit,
            tie,
            prefilter,
            prefilter_exact,
            predicate_columns,
            columns,
            predicate,
        )
    }

    fn index_readable(&self, i: IndexId) -> bool {
        self.inner.index_readable(i)
    }

    fn bitmap_scan(&self, s: &rizzdb_txn::BitmapScan, columns: &[ColumnId]) -> Result<Batch> {
        self.inner.bitmap_scan(s, columns)
    }

    fn try_bitmap_scan(&self, s: &rizzdb_txn::BitmapScan, columns: &[ColumnId]) -> Result<Batch> {
        self.inner.try_bitmap_scan(s, columns)
    }

    fn bitmap_estimate(&self, s: &rizzdb_txn::BitmapScan) -> Option<rizzdb_txn::Estimate> {
        self.inner.bitmap_estimate(s)
    }

    fn facet_counts_filtered(
        &self,
        r: &rizzdb_txn::FacetRequest,
    ) -> Result<rizzdb_txn::FacetCounts> {
        self.inner.facet_counts_filtered(r)
    }

    fn try_facet_counts_filtered(
        &self,
        r: &rizzdb_txn::FacetRequest,
    ) -> Result<rizzdb_txn::FacetCounts> {
        self.inner.try_facet_counts_filtered(r)
    }

    fn facet_candidates(
        &self,
        r: &rizzdb_txn::FacetRequest,
        columns: &[ColumnId],
    ) -> Result<Batch> {
        self.inner.facet_candidates(r, columns)
    }

    fn try_facet_candidates(
        &self,
        r: &rizzdb_txn::FacetRequest,
        columns: &[ColumnId],
    ) -> Result<Batch> {
        self.inner.try_facet_candidates(r, columns)
    }

    fn facet_candidates_estimate(
        &self,
        r: &rizzdb_txn::FacetRequest,
    ) -> Option<rizzdb_txn::Estimate> {
        self.inner.facet_candidates_estimate(r)
    }

    fn fts_search(
        &self,
        index: &str,
        query: &str,
        within: Option<&rizzdb_txn::Candidates>,
        limit: usize,
    ) -> Result<rizzdb_txn::FtsHits> {
        self.inner.fts_search(index, query, within, limit)
    }

    fn fts_rank(
        &self,
        index: &str,
        query: &str,
        within: Option<&rizzdb_txn::Candidates>,
        limit: usize,
    ) -> Result<Vec<RowId>> {
        self.inner.fts_rank(index, query, within, limit)
    }

    fn json_bitmap_eval(
        &self,
        index: IndexId,
        preds: &[rizzdb_txn::JsonBitmapPred<'_>],
    ) -> Result<rizzdb_txn::Candidates> {
        self.inner.json_bitmap_eval(index, preds)
    }

    fn json_bitmap_facet_counts(
        &self,
        index: IndexId,
        base: Option<&rizzdb_txn::Candidates>,
        base_not: Option<&rizzdb_txn::Candidates>,
        ranges: &[(String, DataType, ValueRange)],
        selections: &[(String, Vec<Value>)],
        counts: &[String],
    ) -> Result<rizzdb_txn::JsonFacetResult> {
        self.inner
            .json_bitmap_facet_counts(index, base, base_not, ranges, selections, counts)
    }

    fn fetch_rows_columns(&self, t: TableId, ids: &[RowId], columns: &[ColumnId]) -> Result<Batch> {
        if let Some(view) = CatalogView::from_table_id(t) {
            let full = self.materialize_batch(view, columns)?;
            let set: std::collections::BTreeSet<RowId> = ids.iter().copied().collect();
            let keep: Vec<usize> = full
                .row_ids
                .iter()
                .enumerate()
                .filter_map(|(i, id)| set.contains(id).then_some(i))
                .collect();
            return Ok(Batch {
                row_ids: keep.iter().map(|&i| full.row_ids[i]).collect(),
                columns: full.columns.iter().map(|c| c.gather(&keep)).collect(),
            });
        }
        // whole-read: forwards the trait call to the wrapped reader.
        self.inner.fetch_rows_columns(t, ids, columns)
    }

    fn rows<'r>(&'r self, t: TableId, columns: &'r [ColumnId]) -> Result<Batches<'r>> {
        if let Some(view) = CatalogView::from_table_id(t) {
            let batch = self.materialize_batch(view, columns)?;
            return if batch.is_empty() {
                Ok(Box::new(std::iter::empty()))
            } else {
                Ok(Box::new(std::iter::once(Ok(batch))))
            };
        }
        self.inner.rows(t, columns)
    }

    fn table_columns<'r>(
        &'r self,
        t: TableId,
        columns: &'r [ColumnId],
        filter: &'r [ValueRange],
    ) -> Result<Batches<'r>> {
        if CatalogView::from_table_id(t).is_some() {
            return self.rows(t, columns);
        }
        self.inner.table_columns(t, columns, filter)
    }

    fn table_columns_filtered<'r>(
        &'r self,
        t: TableId,
        columns: &'r [ColumnId],
        filter: &'r [ValueRange],
        text_filters: &'r [rizzdb_core::TextFilter],
    ) -> Result<Batches<'r>> {
        if CatalogView::from_table_id(t).is_some() {
            return self.rows(t, columns);
        }
        self.inner
            .table_columns_filtered(t, columns, filter, text_filters)
    }

    fn table_columns_json<'r>(
        &'r self,
        t: TableId,
        columns: &'r [ColumnId],
        filter: &'r [ValueRange],
        text_filters: &'r [rizzdb_core::TextFilter],
        json_filters: &'r [rizzdb_core::JsonPathFilter],
        json_projs: &'r [rizzdb_core::JsonPathProj],
    ) -> Result<Batches<'r>> {
        if CatalogView::from_table_id(t).is_some() {
            return self.rows(t, columns);
        }
        self.inner
            .table_columns_json(t, columns, filter, text_filters, json_filters, json_projs)
    }

    fn scan_range_stream<'r>(
        &'r self,
        t: TableId,
        range: &KeyRange,
        keep: &rizzdb_txn::IndexKeep,
        columns: &'r [ColumnId],
    ) -> Result<crate::reader::Batches<'r>> {
        self.inner.scan_range_stream(t, range, keep, columns)
    }

    fn index_ranges_stream<'r>(
        &'r self,
        t: TableId,
        i: IndexId,
        ranges: &[KeyRange],
        keep: &rizzdb_txn::IndexKeep,
        shared_limit: bool,
        columns: &'r [ColumnId],
    ) -> Result<crate::reader::Batches<'r>> {
        self.inner
            .index_ranges_stream(t, i, ranges, keep, shared_limit, columns)
    }

    fn scan_range_keep_columns(
        &self,
        t: TableId,
        range: &KeyRange,
        keep: &rizzdb_txn::IndexKeep,
        columns: &[ColumnId],
    ) -> Result<Batch> {
        // whole-read: forwards the trait call to the wrapped reader.
        self.inner.scan_range_keep_columns(t, range, keep, columns)
    }

    fn try_facet_matched_rows(
        &self,
        r: &rizzdb_txn::FacetRequest,
    ) -> Result<Option<rizzdb_txn::Candidates>> {
        self.inner.try_facet_matched_rows(r)
    }

    fn index_entries_within(
        &self,
        i: IndexId,
        desc: bool,
        limit: usize,
        tie: usize,
        allowed: &rizzdb_txn::Candidates,
        max_entries: usize,
    ) -> Result<Option<rizzdb_txn::IndexEntries>> {
        self.inner
            .index_entries_within(i, desc, limit, tie, allowed, max_entries)
    }

    fn index_entries_within_range(
        &self,
        i: IndexId,
        range: &KeyRange,
        desc: bool,
        limit: usize,
        tie: usize,
        allowed: &rizzdb_txn::Candidates,
        max_entries: usize,
    ) -> Result<Option<rizzdb_txn::IndexEntries>> {
        self.inner
            .index_entries_within_range(i, range, desc, limit, tie, allowed, max_entries)
    }

    fn fts_rank_scored(
        &self,
        index: &str,
        query: &str,
        within: Option<&rizzdb_txn::Candidates>,
        limit: usize,
    ) -> Result<Vec<(RowId, f32)>> {
        self.inner.fts_rank_scored(index, query, within, limit)
    }

    fn fts_rank_scored_with_ties(
        &self,
        index: &str,
        query: &str,
        within: Option<&rizzdb_txn::Candidates>,
        limit: usize,
    ) -> Result<Vec<(RowId, f32)>> {
        self.inner
            .fts_rank_scored_with_ties(index, query, within, limit)
    }
}
