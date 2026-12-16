//! Virtual `pg_catalog` and `information_schema` system views synthesized on demand from the
//! active MVCC snapshot (`Reader::live_tables` + `Reader::indexes_of`; ADR-0057).

use std::cell::RefCell;
use std::collections::HashMap;

use rizzdb_core::{
    Batch, Column, ColumnDef, ColumnId, DataType, ForeignKeyAction, IndexDef, IndexId, KeyRange,
    Result, Row, RowId, TableDef, TableId, TableStorage, Value, ValueRange,
};

use crate::reader::{Batches, Reader};

use super::fk::fk_display_name;
use super::parser::{OrderTarget, SelectItem, SelectStmt, SqlExpr};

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

pub(super) fn table_oid(id: TableId) -> i64 {
    100_000 + i64::from(id.get())
}

pub(super) fn pk_index_oid(id: TableId) -> i64 {
    200_000 + i64::from(id.get())
}

pub(super) fn sec_index_oid(id: IndexId) -> i64 {
    300_000 + i64::from(id.get())
}

fn pk_con_oid(id: TableId) -> i64 {
    400_000 + i64::from(id.get())
}

fn uniq_con_oid(id: IndexId) -> i64 {
    500_000 + i64::from(id.get())
}

fn check_con_oid(id: TableId, idx: usize) -> i64 {
    600_000 + i64::from(id.get()) * 1000 + idx as i64
}

fn fk_con_oid(id: TableId, idx: usize) -> i64 {
    700_000 + i64::from(id.get()) * 1000 + idx as i64
}

fn attrdef_oid(id: TableId, attnum: i64) -> i64 {
    800_000 + i64::from(id.get()) * 1000 + attnum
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
                ("reloptions", Text),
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
                ("indkey", Text),
                ("indcollation", Text),
                ("indclass", Text),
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
                ("conkey", Text),
                ("confkey", Text),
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
                ("polroles", Text),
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
                ("stxkeys", Text),
                ("stxkind", Text),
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
                ("prattrs", Text),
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

fn format_int2_array(nums: &[i64]) -> String {
    let inner = nums
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",");
    format!("{{{inner}}}")
}

fn format_int2_vector(nums: &[i64]) -> String {
    nums.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(" ")
}

fn format_pk_indexdef(def: &TableDef) -> String {
    let cols = def
        .primary_key
        .iter()
        .map(|cid| def.columns[cid.index()].name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "CREATE UNIQUE INDEX {}_pkey ON public.{} USING btree ({cols})",
        def.name, def.name
    )
}

fn format_sec_indexdef(def: &TableDef, ix: &IndexDef) -> String {
    let unique = if ix.is_unique() { "UNIQUE " } else { "" };
    let cols = ix
        .columns()
        .iter()
        .map(|cid| def.columns[cid.index()].name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "CREATE {unique}INDEX {} ON public.{} USING btree ({cols})",
        ix.name, def.name
    )
}

fn format_pk_constraintdef(def: &TableDef) -> String {
    let cols = def
        .primary_key
        .iter()
        .map(|cid| def.columns[cid.index()].name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    format!("PRIMARY KEY ({cols})")
}

fn format_unique_constraintdef(def: &TableDef, ix: &IndexDef) -> String {
    let cols = ix
        .columns()
        .iter()
        .map(|cid| def.columns[cid.index()].name.as_str())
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
        .map(|cid| child_def.columns[cid.index()].name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let (pname, pcols) = match parent_def {
        Some(pdef) => (
            pdef.name.as_str(),
            fk.parent_columns
                .iter()
                .map(|cid| pdef.columns[cid.index()].name.as_str())
                .collect::<Vec<_>>()
                .join(", "),
        ),
        None => ("unknown", String::new()),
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

/// Snapshot-scoped lookup tables for `pg_get_constraintdef`, `pg_get_indexdef`, and `::regclass`
/// (ADR-0057).
#[derive(Default)]
pub(super) struct CatalogFnSnapshot {
    constraint_defs: HashMap<i64, String>,
    index_defs: HashMap<i64, String>,
    table_names: HashMap<i64, String>,
}

impl CatalogFnSnapshot {
    /// The definitions and names of the catalog `reader` sees.
    pub(super) fn of(reader: &(impl Reader + ?Sized)) -> Self {
        let tables = reader.live_tables();
        let by_id: HashMap<TableId, &TableDef> = tables.iter().map(|t| (t.id, t)).collect();
        let mut snap = CatalogFnSnapshot::default();
        for def in &tables {
            snap.table_names.insert(table_oid(def.id), def.name.clone());
            if def.has_primary_key() {
                snap.index_defs
                    .insert(pk_index_oid(def.id), format_pk_indexdef(def));
                snap.constraint_defs
                    .insert(pk_con_oid(def.id), format_pk_constraintdef(def));
            }
            for ix in reader.indexes_of(def.id) {
                snap.index_defs
                    .insert(sec_index_oid(ix.id), format_sec_indexdef(def, &ix));
                if ix.is_unique() {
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
        snap
    }

    pub(super) fn constraintdef(&self, oid: i64) -> Option<String> {
        self.constraint_defs.get(&oid).cloned()
    }

    pub(super) fn indexdef(&self, oid: i64) -> Option<String> {
        self.index_defs.get(&oid).cloned()
    }

    pub(super) fn regclass(&self, oid: i64) -> Option<String> {
        self.table_names.get(&oid).cloned()
    }

    /// The OID of the relation `name` (optionally `public.`-qualified or quoted) names.
    pub(super) fn regclass_oid(&self, name: &str) -> Option<i64> {
        let trimmed = name.trim();
        let bare = trimmed
            .strip_prefix("public.")
            .or_else(|| trimmed.strip_prefix("PUBLIC."))
            .unwrap_or(trimmed);
        let target = if bare.len() >= 2 && bare.starts_with('"') && bare.ends_with('"') {
            bare[1..bare.len() - 1].replace("\"\"", "\"")
        } else {
            bare.to_ascii_lowercase()
        };
        self.table_names
            .iter()
            .find(|(_, v)| **v == target)
            .map(|(k, _)| *k)
    }
}

thread_local! {
    static CATALOG_FN_SNAPSHOT: RefCell<Option<CatalogFnSnapshot>> = const { RefCell::new(None) };
}

/// RAII guard installing snapshot-scoped `pg_get_constraintdef`/`pg_get_indexdef`/`::regclass`
/// definitions for catalog queries.
pub(super) struct CatalogFnGuard {
    prev: Option<CatalogFnSnapshot>,
    active: bool,
}

impl CatalogFnGuard {
    pub(super) fn enter_if_needed(reader: &impl Reader, select: &SelectStmt) -> Self {
        if !select_needs_catalog_fn_ctx(select) {
            return Self {
                prev: None,
                active: false,
            };
        }
        let snap = CatalogFnSnapshot::of(reader);
        let prev = CATALOG_FN_SNAPSHOT.with(|cell| cell.borrow_mut().replace(snap));
        Self { prev, active: true }
    }
}

impl Drop for CatalogFnGuard {
    fn drop(&mut self) {
        if self.active {
            let prev = self.prev.take();
            CATALOG_FN_SNAPSHOT.with(|cell| {
                *cell.borrow_mut() = prev;
            });
        }
    }
}

/// `f` of the catalog snapshot the executing statement installed, if any.
pub(super) fn with_snapshot<T>(f: impl FnOnce(Option<&CatalogFnSnapshot>) -> T) -> T {
    CATALOG_FN_SNAPSHOT.with(|cell| f(cell.borrow().as_ref()))
}

pub(super) fn lookup_regclass_oid(name: &str) -> Option<i64> {
    with_snapshot(|snap| snap.and_then(|s| s.regclass_oid(name)))
}

fn select_needs_catalog_fn_ctx(select: &SelectStmt) -> bool {
    let check_expr = expr_calls_catalog_def_fn;
    select
        .ctes
        .iter()
        .any(|c| select_needs_catalog_fn_ctx(&c.query))
        || select
            .unions
            .iter()
            .any(|(_, b)| select_needs_catalog_fn_ctx(b))
        || select.from.as_ref().is_some_and(|t| {
            t.subquery
                .as_deref()
                .is_some_and(select_needs_catalog_fn_ctx)
                || t.table_func
                    .as_ref()
                    .is_some_and(|(_, args)| args.iter().any(check_expr))
        })
        || select.joins.iter().any(|j| {
            j.table
                .subquery
                .as_deref()
                .is_some_and(select_needs_catalog_fn_ctx)
                || j.table
                    .table_func
                    .as_ref()
                    .is_some_and(|(_, args)| args.iter().any(check_expr))
                || j.on.as_ref().is_some_and(check_expr)
        })
        || select.filter.as_ref().is_some_and(check_expr)
        || select.having.as_ref().is_some_and(check_expr)
        || select.group_by.iter().any(check_expr)
        || select.items.iter().any(|it| match it {
            SelectItem::Expr { expr, .. } => check_expr(expr),
            _ => false,
        })
        || select.order_by.iter().any(|o| match &o.target {
            OrderTarget::Expr(e) => check_expr(e),
            _ => false,
        })
}

fn expr_calls_catalog_def_fn(expr: &SqlExpr) -> bool {
    match expr {
        SqlExpr::Func { name, args } => {
            matches!(
                name.as_str(),
                "PG_GET_CONSTRAINTDEF" | "PG_GET_INDEXDEF" | "PG_REGCLASS" | "TO_REGCLASS"
            ) || args.iter().any(expr_calls_catalog_def_fn)
        }
        SqlExpr::InSubquery { expr, subquery, .. } => {
            expr_calls_catalog_def_fn(expr) || select_needs_catalog_fn_ctx(subquery)
        }
        SqlExpr::Exists { subquery, .. }
        | SqlExpr::ScalarSubquery(subquery)
        | SqlExpr::ArraySubquery(subquery) => select_needs_catalog_fn_ctx(subquery),
        SqlExpr::Agg { arg, .. } => arg.as_deref().is_some_and(expr_calls_catalog_def_fn),
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => expr_calls_catalog_def_fn(a) || expr_calls_catalog_def_fn(b),
        SqlExpr::Not(a)
        | SqlExpr::IsNull(a)
        | SqlExpr::Neg(a)
        | SqlExpr::Cast { expr: a, .. }
        | SqlExpr::InSet { expr: a, .. } => expr_calls_catalog_def_fn(a),
        SqlExpr::Like { expr, pattern, .. } => {
            expr_calls_catalog_def_fn(expr) || expr_calls_catalog_def_fn(pattern)
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand.as_deref().is_some_and(expr_calls_catalog_def_fn)
                || branches
                    .iter()
                    .any(|(w, t)| expr_calls_catalog_def_fn(w) || expr_calls_catalog_def_fn(t))
                || else_expr.as_deref().is_some_and(expr_calls_catalog_def_fn)
        }
        SqlExpr::Column(_) | SqlExpr::Literal(_) | SqlExpr::Param(_) => false,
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

    fn materialize_rows(&self, view: CatalogView) -> Vec<Vec<Value>> {
        let tables = self.inner.live_tables();
        match view {
            CatalogView::PgNamespace => vec![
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
            ],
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
                        Value::text(&def.name),
                        Value::Int64(OID_NS_PUBLIC),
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
                    // Implicit primary-key index entry (`relkind = 'i'`).
                    if def.has_primary_key() {
                        rows.push(pg_class_index_row(
                            pk_index_oid(def.id),
                            &format!("{}_pkey", def.name),
                            def.primary_key.len() as i64,
                            est,
                        ));
                    }
                    // Secondary index entries (`relkind = 'i'`).
                    for ix in self.inner.indexes_of(def.id) {
                        rows.push(pg_class_index_row(
                            sec_index_oid(ix.id),
                            &ix.name,
                            ix.columns().len() as i64,
                            est,
                        ));
                    }
                }
                rows
            }
            CatalogView::PgAttribute => {
                let mut rows = Vec::new();
                for def in &tables {
                    let relid = table_oid(def.id);
                    for (pos, (cid, col)) in def.live_columns().enumerate() {
                        let attnum = (pos as i64) + 1;
                        let has_def = def.constraints.default_exprs.contains_key(&cid)
                            || def.default_of(cid) != &Value::Null;
                        let dt = col.data_type;
                        rows.push(vec![
                            Value::Int64(relid),
                            Value::text(&col.name),
                            Value::Int64(i64::from(dt.pg_oid())),
                            Value::Int64(-1),
                            Value::Int64(i64::from(dt.pg_type_size())),
                            Value::Int64(attnum),
                            Value::Int64(0),
                            Value::Int64(-1),
                            Value::Int64(i64::from(dt.pg_typmod())),
                            Value::Bool(dt.pg_byval()),
                            Value::text(dt.pg_storage_code()),
                            Value::text(dt.pg_align_code()),
                            Value::Bool(!col.nullable),
                            Value::Bool(has_def),
                            Value::Bool(false),
                            Value::text(""),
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
                rows
            }
            CatalogView::PgIndex => {
                let mut rows = Vec::new();
                for def in &tables {
                    let relid = table_oid(def.id);
                    if def.has_primary_key() {
                        let pk_attnums: Vec<i64> =
                            def.primary_key.iter().map(|&c| attnum_of(def, c)).collect();
                        rows.push(pg_index_row(
                            pk_index_oid(def.id),
                            relid,
                            &pk_attnums,
                            true,
                            true,
                        ));
                    }
                    for ix in self.inner.indexes_of(def.id) {
                        let attnums: Vec<i64> =
                            ix.columns().iter().map(|&c| attnum_of(def, c)).collect();
                        rows.push(pg_index_row(
                            sec_index_oid(ix.id),
                            relid,
                            &attnums,
                            ix.is_unique(),
                            false,
                        ));
                    }
                }
                rows
            }
            CatalogView::PgConstraint => {
                let by_id: HashMap<TableId, &TableDef> = tables.iter().map(|t| (t.id, t)).collect();
                let mut rows = Vec::new();
                for def in &tables {
                    let relid = table_oid(def.id);
                    if def.has_primary_key() {
                        let pk_attnums: Vec<i64> =
                            def.primary_key.iter().map(|&c| attnum_of(def, c)).collect();
                        // PRIMARY KEY constraint (`contype = 'p'`).
                        rows.push(vec![
                            Value::Int64(pk_con_oid(def.id)),
                            Value::text(&format!("{}_pkey", def.name)),
                            Value::Int64(OID_NS_PUBLIC),
                            Value::text("p"),
                            Value::Bool(false),
                            Value::Bool(false),
                            Value::Bool(true),
                            Value::Int64(relid),
                            Value::Int64(0),
                            Value::Int64(pk_index_oid(def.id)),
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
                            Value::text(&format_int2_array(&pk_attnums)),
                            Value::Null,
                            Value::Null,
                        ]);
                    }
                    // UNIQUE constraints backed by unique indexes (`contype = 'u'`).
                    for ix in self.inner.indexes_of(def.id) {
                        if !ix.is_unique() {
                            continue;
                        }
                        let attnums: Vec<i64> =
                            ix.columns().iter().map(|&c| attnum_of(def, c)).collect();
                        rows.push(vec![
                            Value::Int64(uniq_con_oid(ix.id)),
                            Value::text(&ix.name),
                            Value::Int64(OID_NS_PUBLIC),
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
                            Value::text(&format_int2_array(&attnums)),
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
                            Value::Int64(OID_NS_PUBLIC),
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
                            let matches_pk = pdef.is_some_and(|p| {
                                if !p.has_primary_key() {
                                    return false;
                                }
                                let mut pk_s = p.primary_key.clone();
                                pk_s.sort_unstable();
                                pk_s == target_sorted
                            });
                            if matches_pk {
                                pk_index_oid(fk.parent_table)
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
                                    .map_or(0, |ix| sec_index_oid(ix.id))
                            }
                        };
                        rows.push(vec![
                            Value::Int64(fk_con_oid(def.id, k)),
                            Value::text(&fk_display_name(def, fk)),
                            Value::Int64(OID_NS_PUBLIC),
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
                            Value::text(&format_int2_array(&c_attnums)),
                            Value::text(&format_int2_array(&p_attnums)),
                            Value::Null,
                        ]);
                    }
                }
                rows
            }
            CatalogView::PgAttrdef => {
                let mut rows = Vec::new();
                for def in &tables {
                    let relid = table_oid(def.id);
                    for (pos, (cid, _)) in def.live_columns().enumerate() {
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
                    vec![
                        Value::text("public"),
                        Value::text(&def.name),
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
                    if def.has_primary_key() {
                        rows.push(vec![
                            Value::text("public"),
                            Value::text(&def.name),
                            Value::text(&format!("{}_pkey", def.name)),
                            Value::Null,
                            Value::text(&format_pk_indexdef(def)),
                        ]);
                    }
                    for ix in self.inner.indexes_of(def.id) {
                        rows.push(vec![
                            Value::text("public"),
                            Value::text(&def.name),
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
            CatalogView::InfoSchemata => vec![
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
            ],
            CatalogView::InfoTables => tables
                .iter()
                .map(|def| {
                    vec![
                        Value::text("rizzdb"),
                        Value::text("public"),
                        Value::text(&def.name),
                        Value::text("BASE TABLE"),
                    ]
                })
                .collect(),
            CatalogView::InfoColumns => {
                let mut rows = Vec::new();
                for def in &tables {
                    for (pos, (cid, col)) in def.live_columns().enumerate() {
                        let col_default = if let Some(sql) = def.constraints.default_exprs.get(&cid)
                        {
                            Value::text(sql)
                        } else {
                            def.default_of(cid)
                                .format_text()
                                .map_or(Value::Null, |s| Value::text(&s))
                        };
                        let bound = def.constraints.type_bounds.get(&cid).copied();
                        let (data_type_str, char_max_len, (num_prec, num_scale), udt_name) =
                            match bound {
                                Some(rizzdb_core::ColumnTypeBound::SmallInt) => {
                                    ("smallint", Value::Null, (Some(16), Some(0)), "int2")
                                }
                                Some(rizzdb_core::ColumnTypeBound::Int) => {
                                    ("integer", Value::Null, (Some(32), Some(0)), "int4")
                                }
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
                            Value::text("public"),
                            Value::text(&def.name),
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
                    if def.has_primary_key() {
                        rows.push(vec![
                            Value::text("rizzdb"),
                            Value::text("public"),
                            Value::text(&format!("{}_pkey", def.name)),
                            Value::text("rizzdb"),
                            Value::text("public"),
                            Value::text(&def.name),
                            Value::text("PRIMARY KEY"),
                            Value::text("NO"),
                            Value::text("NO"),
                            Value::text("YES"),
                        ]);
                    }
                    for ix in self.inner.indexes_of(def.id) {
                        if !ix.is_unique() {
                            continue;
                        }
                        rows.push(vec![
                            Value::text("rizzdb"),
                            Value::text("public"),
                            Value::text(&ix.name),
                            Value::text("rizzdb"),
                            Value::text("public"),
                            Value::text(&def.name),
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
                            .unwrap_or_else(|| format!("{}_check_{}", def.name, k + 1));
                        rows.push(vec![
                            Value::text("rizzdb"),
                            Value::text("public"),
                            Value::text(&cname),
                            Value::text("rizzdb"),
                            Value::text("public"),
                            Value::text(&def.name),
                            Value::text("CHECK"),
                            Value::text("NO"),
                            Value::text("NO"),
                            Value::text("YES"),
                        ]);
                    }
                    for fk in &def.constraints.foreign_keys {
                        rows.push(vec![
                            Value::text("rizzdb"),
                            Value::text("public"),
                            Value::text(&fk_display_name(def, fk)),
                            Value::text("rizzdb"),
                            Value::text("public"),
                            Value::text(&def.name),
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
                    let pk_name = format!("{}_pkey", def.name);
                    for (pos, &cid) in def.primary_key.iter().enumerate() {
                        rows.push(vec![
                            Value::text("rizzdb"),
                            Value::text("public"),
                            Value::text(&pk_name),
                            Value::text("rizzdb"),
                            Value::text("public"),
                            Value::text(&def.name),
                            Value::text(&def.columns[cid.index()].name),
                            Value::Int64((pos as i64) + 1),
                            Value::Null,
                        ]);
                    }
                    for ix in self.inner.indexes_of(def.id) {
                        if !ix.is_unique() {
                            continue;
                        }
                        for (pos, &cid) in ix.columns().iter().enumerate() {
                            rows.push(vec![
                                Value::text("rizzdb"),
                                Value::text("public"),
                                Value::text(&ix.name),
                                Value::text("rizzdb"),
                                Value::text("public"),
                                Value::text(&def.name),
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
                                Value::text("public"),
                                Value::text(&fk_name),
                                Value::text("rizzdb"),
                                Value::text("public"),
                                Value::text(&def.name),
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
                    for fk in &def.constraints.foreign_keys {
                        let mut target_sorted = fk.parent_columns.clone();
                        target_sorted.sort_unstable();
                        let pdef = by_id.get(&fk.parent_table).copied();
                        let matches_pk = pdef.is_some_and(|p| {
                            if !p.has_primary_key() {
                                return false;
                            }
                            let mut pk_s = p.primary_key.clone();
                            pk_s.sort_unstable();
                            pk_s == target_sorted
                        });
                        let parent_con = if matches_pk {
                            pdef.map(|p| format!("{}_pkey", p.name))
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
                                .or_else(|| pdef.map(|p| format!("{}_pkey", p.name)))
                                .unwrap_or_else(|| "unknown_pkey".to_owned())
                        };
                        rows.push(vec![
                            Value::text("rizzdb"),
                            Value::text("public"),
                            Value::text(&fk_display_name(def, fk)),
                            Value::text("rizzdb"),
                            Value::text("public"),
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
                    for (k, chk) in def.constraints.checks.iter().enumerate() {
                        let cname = chk
                            .name
                            .clone()
                            .unwrap_or_else(|| format!("{}_check_{}", def.name, k + 1));
                        rows.push(vec![
                            Value::text("rizzdb"),
                            Value::text("public"),
                            Value::text(&cname),
                            Value::text(&chk.expr),
                        ]);
                    }
                }
                rows
            }
            CatalogView::PgDescription
            | CatalogView::PgInherits
            | CatalogView::PgRules
            | CatalogView::PgTrigger
            | CatalogView::PgEnum
            | CatalogView::PgViews
            | CatalogView::PgMatviews
            | CatalogView::PgSequences
            | CatalogView::PgPolicy
            | CatalogView::PgStatisticExt
            | CatalogView::PgPublication
            | CatalogView::PgPublicationRel
            | CatalogView::PgPublicationNamespace
            | CatalogView::PgOpclass
            | CatalogView::PgSequence
            | CatalogView::InfoViews => Vec::new(),
        }
    }

    pub(super) fn materialize_batch(&self, view: CatalogView, columns: &[ColumnId]) -> Batch {
        let schema = view.schema_cols();
        let rows = self.materialize_rows(view);
        let row_ids: Vec<RowId> = (0..rows.len() as u64).map(RowId::new).collect();
        let mut cols: Vec<Column> = columns
            .iter()
            .map(|c| Column::with_capacity(schema[c.index()].1, rows.len()))
            .collect();
        for row in &rows {
            for (dst, &cid) in cols.iter_mut().zip(columns) {
                dst.push(&row[cid.index()]);
            }
        }
        Batch {
            row_ids,
            columns: cols,
        }
    }
}

fn pg_class_index_row(oid: i64, name: &str, natts: i64, tuples: f64) -> Vec<Value> {
    vec![
        Value::Int64(oid),
        Value::text(name),
        Value::Int64(OID_NS_PUBLIC),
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
        Value::text(&format_int2_vector(attnums)),
        Value::text(&format_int2_vector(&zeros)),
        Value::text(&format_int2_vector(&zeros)),
        Value::text(&format_int2_vector(&zeros)),
        Value::Null,
        Value::Null,
    ]
}

fn pg_type_rows() -> Vec<Vec<Value>> {
    // (oid, typname, typlen, typbyval, typcategory)
    let types: &[(i64, &str, i64, bool, &str)] = &[
        (16, "bool", 1, true, "B"),
        (17, "bytea", -1, false, "U"),
        (19, "name", 64, false, "S"),
        (20, "int8", 8, true, "N"),
        (21, "int2", 2, true, "N"),
        (23, "int4", 4, true, "N"),
        (25, "text", -1, false, "S"),
        (26, "oid", 4, true, "N"),
        (114, "json", -1, false, "U"),
        (700, "float4", 4, true, "N"),
        (701, "float8", 8, true, "N"),
        (1042, "bpchar", -1, false, "S"),
        (1043, "varchar", -1, false, "S"),
        (1082, "date", 4, true, "D"),
        (1114, "timestamp", 8, true, "D"),
        (1184, "timestamptz", 8, true, "D"),
        (1700, "numeric", -1, false, "N"),
        (2205, "regclass", 4, true, "N"),
        (2206, "regtype", 4, true, "N"),
        (2950, "uuid", 16, false, "U"),
        (3802, "jsonb", -1, false, "U"),
    ];
    types
        .iter()
        .map(|&(oid, name, typlen, byval, cat)| {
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
                Value::Int64(0),
                Value::Int64(0),
                Value::Int64(0),
                Value::Int64(-1),
                Value::Bool(false),
                Value::Int64(if matches!(oid, 19 | 25 | 1042 | 1043) {
                    OID_COLLATION_DEFAULT
                } else {
                    0
                }),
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
        // Real user tables always win for unqualified names unless no user table exists;
        // schema-qualified `pg_catalog.*` and `information_schema.*` always resolve to views.
        if name.contains('.')
            && let Some(view) = CatalogView::from_name(name)
        {
            return Ok(view.table_id());
        }
        match self.inner.table_id(name) {
            Ok(id) => Ok(id),
            Err(err) => {
                if let Some(view) = CatalogView::from_name(name) {
                    Ok(view.table_id())
                } else {
                    Err(err)
                }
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

    fn indexes_of(&self, t: TableId) -> Vec<IndexDef> {
        if CatalogView::from_table_id(t).is_some() {
            return Vec::new();
        }
        self.inner.indexes_of(t)
    }

    fn scan(&self, t: TableId) -> Result<Vec<(RowId, Row)>> {
        if let Some(view) = CatalogView::from_table_id(t) {
            let rows = self
                .materialize_rows(view)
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

    fn pk_extreme(&self, t: TableId, range: &KeyRange, max: bool) -> Result<Option<Vec<Value>>> {
        if CatalogView::from_table_id(t).is_some() {
            return Ok(None);
        }
        self.inner.pk_extreme(t, range, max)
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
            let full = self.materialize_batch(view, columns);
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
            let batch = self.materialize_batch(view, columns);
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

    fn scan_range_filter_limit(
        &self,
        t: TableId,
        range: &KeyRange,
        desc: bool,
        limit: usize,
        tie: &std::ops::Range<usize>,
        prefilter: Option<&rizzdb_txn::BitmapScan>,
        predicate_columns: &[ColumnId],
        predicate: &mut dyn FnMut(&Row) -> bool,
    ) -> Result<Vec<(RowId, Row)>> {
        self.inner.scan_range_filter_limit(
            t,
            range,
            desc,
            limit,
            tie,
            prefilter,
            predicate_columns,
            predicate,
        )
    }

    fn scan_range_filter_limit_columns(
        &self,
        t: TableId,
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
        self.inner.scan_range_filter_limit_columns(
            t,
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

    fn key_entries_within(
        &self,
        t: TableId,
        desc: bool,
        limit: usize,
        allowed: &rizzdb_txn::Candidates,
        max_entries: usize,
    ) -> Result<Option<Vec<RowId>>> {
        self.inner
            .key_entries_within(t, desc, limit, allowed, max_entries)
    }

    fn key_entries_within_range(
        &self,
        t: TableId,
        range: &KeyRange,
        desc: bool,
        limit: usize,
        allowed: &rizzdb_txn::Candidates,
        max_entries: usize,
    ) -> Result<Option<Vec<RowId>>> {
        self.inner
            .key_entries_within_range(t, range, desc, limit, allowed, max_entries)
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

/// Returns `true` if `select` references any virtual `pg_catalog` or `information_schema` view.
pub(crate) fn select_references_catalog(select: &SelectStmt) -> bool {
    let from_is_cat = select.from.as_ref().is_some_and(|t| {
        t.subquery.as_deref().is_some_and(select_references_catalog)
            || t.table_func
                .as_ref()
                .is_some_and(|(_, args)| args.iter().any(expr_references_catalog))
            || (t.table_func.is_none() && CatalogView::from_name(&t.name).is_some())
    });
    from_is_cat
        || select
            .ctes
            .iter()
            .any(|c| select_references_catalog(&c.query))
        || select
            .unions
            .iter()
            .any(|(_, b)| select_references_catalog(b))
        || select.joins.iter().any(|j| {
            j.table
                .subquery
                .as_deref()
                .is_some_and(select_references_catalog)
                || j.table
                    .table_func
                    .as_ref()
                    .is_some_and(|(_, args)| args.iter().any(expr_references_catalog))
                || (j.table.table_func.is_none() && CatalogView::from_name(&j.table.name).is_some())
                || j.on.as_ref().is_some_and(expr_references_catalog)
        })
        || select.filter.as_ref().is_some_and(expr_references_catalog)
        || select.having.as_ref().is_some_and(expr_references_catalog)
        || select.group_by.iter().any(expr_references_catalog)
        || select.items.iter().any(|it| match it {
            SelectItem::Expr { expr, .. } => expr_references_catalog(expr),
            _ => false,
        })
        || select.order_by.iter().any(|o| match &o.target {
            OrderTarget::Expr(e) => expr_references_catalog(e),
            _ => false,
        })
}

fn expr_references_catalog(expr: &SqlExpr) -> bool {
    match expr {
        SqlExpr::InSubquery { expr, subquery, .. } => {
            expr_references_catalog(expr) || select_references_catalog(subquery)
        }
        SqlExpr::Exists { subquery, .. }
        | SqlExpr::ScalarSubquery(subquery)
        | SqlExpr::ArraySubquery(subquery) => select_references_catalog(subquery),
        SqlExpr::Agg { arg, .. } => arg.as_deref().is_some_and(expr_references_catalog),
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => expr_references_catalog(a) || expr_references_catalog(b),
        SqlExpr::Not(a)
        | SqlExpr::IsNull(a)
        | SqlExpr::Neg(a)
        | SqlExpr::Cast { expr: a, .. }
        | SqlExpr::InSet { expr: a, .. } => expr_references_catalog(a),
        SqlExpr::Like { expr, pattern, .. } => {
            expr_references_catalog(expr) || expr_references_catalog(pattern)
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand.as_deref().is_some_and(expr_references_catalog)
                || branches
                    .iter()
                    .any(|(w, t)| expr_references_catalog(w) || expr_references_catalog(t))
                || else_expr.as_deref().is_some_and(expr_references_catalog)
        }
        SqlExpr::Func { args, .. } => args.iter().any(expr_references_catalog),
        SqlExpr::Column(_) | SqlExpr::Literal(_) | SqlExpr::Param(_) => false,
    }
}

pub(super) fn is_catalog_oid_col(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "oid"
            | "attrelid"
            | "atttypid"
            | "conrelid"
            | "confrelid"
            | "conindid"
            | "conparentid"
            | "indrelid"
            | "indexrelid"
            | "adrelid"
            | "relnamespace"
            | "reloftype"
            | "relowner"
            | "relam"
            | "reltablespace"
            | "reltoastrelid"
            | "polrelid"
            | "stxrelid"
            | "stxnamespace"
            | "prrelid"
            | "prpubid"
            | "pnpubid"
            | "pnnspid"
            | "tgrelid"
            | "tgparentid"
            | "inhrelid"
            | "inhparent"
            | "typnamespace"
    )
}

/// Rewrites PostgreSQL quoted-OID comparisons (e.g. `c.oid = '100000'`, `a.attrelid = '100000'`)
/// inside `pg_catalog` / `information_schema` queries to `Int64` literals without relaxing strict
/// typing on user tables.
pub(super) fn coerce_catalog_oid_literals(select: &SelectStmt) -> SelectStmt {
    let mut out = select.clone();
    for cte in &mut out.ctes {
        cte.query = coerce_catalog_oid_literals(&cte.query);
    }
    if let Some(ref mut tr) = out.from {
        if let Some(ref mut sub) = tr.subquery {
            **sub = coerce_catalog_oid_literals(sub);
        }
        if let Some((_, ref mut args)) = tr.table_func {
            for a in args {
                *a = coerce_oid_expr(a);
            }
        }
    }
    for j in &mut out.joins {
        if let Some(ref mut sub) = j.table.subquery {
            **sub = coerce_catalog_oid_literals(sub);
        }
        if let Some((_, ref mut args)) = j.table.table_func {
            for a in args {
                *a = coerce_oid_expr(a);
            }
        }
        if let Some(ref mut on) = j.on {
            *on = coerce_oid_expr(on);
        }
    }
    if let Some(ref mut f) = out.filter {
        *f = coerce_oid_expr(f);
    }
    if let Some(ref mut h) = out.having {
        *h = coerce_oid_expr(h);
    }
    for g in &mut out.group_by {
        *g = coerce_oid_expr(g);
    }
    for it in &mut out.items {
        if let SelectItem::Expr { expr, .. } = it {
            *expr = coerce_oid_expr(expr);
        }
    }
    for o in &mut out.order_by {
        if let OrderTarget::Expr(ref mut e) = o.target {
            *e = coerce_oid_expr(e);
        }
    }
    for (_, b) in &mut out.unions {
        *b = coerce_catalog_oid_literals(b);
    }
    out
}

fn coerce_oid_expr(expr: &SqlExpr) -> SqlExpr {
    match expr {
        SqlExpr::Cmp(op, a, b) => {
            let mut na = coerce_oid_expr(a);
            let mut nb = coerce_oid_expr(b);
            match (&na, &nb) {
                // ast: the catalog OID literal-type shim.
                (SqlExpr::Column(c), SqlExpr::Literal(Value::Text(s)))
                    if is_catalog_oid_col(&c.column) =>
                {
                    if let Ok(n) = s.trim().parse::<i64>() {
                        nb = SqlExpr::Literal(Value::Int64(n));
                    }
                }
                // ast: the catalog OID literal-type shim.
                (SqlExpr::Literal(Value::Text(s)), SqlExpr::Column(c))
                    if is_catalog_oid_col(&c.column) =>
                {
                    if let Ok(n) = s.trim().parse::<i64>() {
                        na = SqlExpr::Literal(Value::Int64(n));
                    }
                }
                _ => {}
            }
            SqlExpr::Cmp(*op, Box::new(na), Box::new(nb))
        }
        SqlExpr::And(a, b) => {
            SqlExpr::And(Box::new(coerce_oid_expr(a)), Box::new(coerce_oid_expr(b)))
        }
        SqlExpr::Or(a, b) => {
            SqlExpr::Or(Box::new(coerce_oid_expr(a)), Box::new(coerce_oid_expr(b)))
        }
        SqlExpr::BinOp(op, a, b) => SqlExpr::BinOp(
            *op,
            Box::new(coerce_oid_expr(a)),
            Box::new(coerce_oid_expr(b)),
        ),
        SqlExpr::Not(a) => SqlExpr::Not(Box::new(coerce_oid_expr(a))),
        SqlExpr::IsNull(a) => SqlExpr::IsNull(Box::new(coerce_oid_expr(a))),
        SqlExpr::Neg(a) => SqlExpr::Neg(Box::new(coerce_oid_expr(a))),
        SqlExpr::Cast { expr, target } => SqlExpr::Cast {
            expr: Box::new(coerce_oid_expr(expr)),
            target: target.clone(),
        },
        SqlExpr::Like {
            expr,
            pattern,
            negated,
        } => SqlExpr::Like {
            expr: Box::new(coerce_oid_expr(expr)),
            pattern: Box::new(coerce_oid_expr(pattern)),
            negated: *negated,
        },
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => SqlExpr::Case {
            operand: operand.as_deref().map(|e| Box::new(coerce_oid_expr(e))),
            branches: branches
                .iter()
                .map(|(w, t)| (coerce_oid_expr(w), coerce_oid_expr(t)))
                .collect(),
            else_expr: else_expr.as_deref().map(|e| Box::new(coerce_oid_expr(e))),
        },
        SqlExpr::Func { name, args } => {
            let new_args: Vec<SqlExpr> = args.iter().map(coerce_oid_expr).collect();
            if name == "PG_REGCLASS"
                && new_args.len() == 1
                && let SqlExpr::Literal(Value::Text(s)) = &new_args[0]
            {
                let trimmed = s.trim().trim_matches('"');
                let bare = trimmed
                    .strip_prefix("pg_catalog.")
                    .or_else(|| trimmed.strip_prefix("public."))
                    .unwrap_or(trimmed);
                let oid = trimmed
                    .parse::<i64>()
                    .ok()
                    .or_else(|| lookup_regclass_oid(bare))
                    .unwrap_or(match bare.to_ascii_lowercase().as_str() {
                        "pg_class" => 1259,
                        "pg_attribute" => 1249,
                        "pg_type" => 1247,
                        "pg_constraint" => 2606,
                        "pg_index" => 2610,
                        "pg_namespace" => 2615,
                        _ => 0,
                    });
                return SqlExpr::Literal(Value::Int64(oid));
            }
            SqlExpr::Func {
                name: name.clone(),
                args: new_args,
            }
        }
        SqlExpr::Agg { func, arg } => SqlExpr::Agg {
            func: *func,
            arg: arg.as_deref().map(|a| Box::new(coerce_oid_expr(a))),
        },
        SqlExpr::InSubquery {
            expr,
            subquery,
            negated,
        } => SqlExpr::InSubquery {
            expr: Box::new(coerce_oid_expr(expr)),
            subquery: Box::new(coerce_catalog_oid_literals(subquery)),
            negated: *negated,
        },
        SqlExpr::Exists { subquery, negated } => SqlExpr::Exists {
            subquery: Box::new(coerce_catalog_oid_literals(subquery)),
            negated: *negated,
        },
        SqlExpr::ScalarSubquery(subquery) => {
            SqlExpr::ScalarSubquery(Box::new(coerce_catalog_oid_literals(subquery)))
        }
        SqlExpr::ArraySubquery(subquery) => {
            SqlExpr::ArraySubquery(Box::new(coerce_catalog_oid_literals(subquery)))
        }
        SqlExpr::InSet {
            expr,
            values,
            negated,
        } => SqlExpr::InSet {
            expr: Box::new(coerce_oid_expr(expr)),
            values: std::sync::Arc::clone(values),
            negated: *negated,
        },
        SqlExpr::Column(_) | SqlExpr::Literal(_) | SqlExpr::Param(_) => expr.clone(),
    }
}
