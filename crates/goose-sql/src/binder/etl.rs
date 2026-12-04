// Copyright 2026 GooseDB Developers
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

mod syntax;

use goose_ir::cast;
use goose_ir::DataType;
use goose_ir::Expr;
use goose_ir::Field;
use goose_ir::LogicalPlan;
use goose_ir::Schema;
use goose_ir::SinkFormat;
use goose_ir::SinkOptions;
use goose_ir::SinkSpec;
use goose_ir::SinkWriteMode;
use goose_ir::TableScanSpec;
use sqlparser::ast::ColumnDef;
use sqlparser::ast::ColumnOption;
use sqlparser::ast::CreateTable;
use sqlparser::ast::CreateTableOptions;
use sqlparser::ast::FileFormat;
use sqlparser::ast::HiveDistributionStyle;
use sqlparser::ast::Ident;
use sqlparser::ast::Insert;
use sqlparser::ast::ObjectName;
use sqlparser::ast::ObjectType;
use sqlparser::ast::ShowStatementOptions;
use sqlparser::ast::TableObject;
use syntax::CopySource;
use syntax::CreateSource;
pub(super) use syntax::CustomEtl;
use syntax::ParsedCopy;
use syntax::ParsedCopyFrom;
pub(super) use syntax::ParsedCreate;

use super::declared_name;
use super::etl_options::apply_create_table_clauses;
use super::etl_options::infer_copy_format_from_target;
use super::etl_options::normalize_partition_cols;
use super::etl_options::resolve_partition_col;
use super::etl_options::validate_goose_sink;
use super::etl_options::EtlOptionBuilder;
use super::expr::alias_if_renamed;
use super::expr::bind_data_type;
use super::scan::custom_scan_uri;
use super::scope::fold_unquoted_parts;
use super::scope::ident_parts;
use super::scope::IdentRef;
use super::SinkTableTarget;
use super::SqlBinder;
use super::SqlStatement;
use crate::error::SqlError;

impl SqlBinder<'_> {
    pub(super) fn bind_show_columns(
        &self,
        show_options: &ShowStatementOptions,
    ) -> exn::Result<SqlStatement, SqlError> {
        let Some(parent_name) = show_options
            .show_in
            .as_ref()
            .and_then(|si| si.parent_name.as_ref())
        else {
            exn::bail!(SqlError::invalid_sql(
                "SHOW COLUMNS requires FROM <table> or IN <table>"
            ));
        };
        let table_name = self.resolve_table_reference(parent_name)?;
        if table_name.is_empty() {
            exn::bail!(SqlError::invalid_sql(
                "SHOW COLUMNS requires a non-empty table name"
            ));
        }
        Ok(SqlStatement::DescribeTable { table_name })
    }

    pub(super) fn bind_drop_table(
        &self,
        object_type: &ObjectType,
        if_exists: bool,
        names: &[ObjectName],
        purge: bool,
        temporary: bool,
    ) -> exn::Result<SqlStatement, SqlError> {
        if *object_type != ObjectType::Table {
            exn::bail!(SqlError::invalid_sql(format!(
                "DROP {object_type} is not supported; only DROP TABLE is supported"
            )));
        }
        if names.len() != 1 {
            exn::bail!(SqlError::invalid_sql(
                "DROP TABLE requires exactly one table name"
            ));
        }
        let name = self.resolve_table_reference(&names[0])?;
        if name.is_empty() {
            exn::bail!(SqlError::invalid_sql(
                "DROP TABLE requires a non-empty table name"
            ));
        }
        self.provider.validate_table_write(&name, temporary)?;
        Ok(SqlStatement::DropTable {
            name,
            temporary,
            if_exists,
            purge,
        })
    }

    pub(super) fn bind_create_table_stmt(
        &mut self,
        ct: &CreateTable,
    ) -> exn::Result<SqlStatement, SqlError> {
        if ct.external {
            exn::bail!(SqlError::invalid_sql(
                "CREATE EXTERNAL TABLE is not supported; use ATTACH, CREATE VIEW, or read_<format>(...)"
            ));
        }
        if !ct.constraints.is_empty() {
            exn::bail!(SqlError::invalid_sql(
                "CREATE TABLE with table constraints is not supported"
            ));
        }
        let table_name = fold_unquoted_parts(&ct.name);
        if table_name.is_empty() {
            exn::bail!(SqlError::invalid_sql(
                "CREATE TABLE requires a non-empty table name"
            ));
        }
        self.provider
            .validate_table_write(&table_name, ct.temporary)?;
        let already_exists = self.provider.catalog_table_exists(&table_name)?;

        let location = ct
            .location
            .clone()
            .or_else(|| ct.hive_formats.as_ref().and_then(|hf| hf.location.clone()));

        if ct.temporary {
            return self.bind_create_temp_table(ct, table_name, already_exists, location.is_some());
        }

        let goose_default = self.use_goose_default(&table_name, location.as_deref());
        let write_mode = if ct.or_replace {
            SinkWriteMode::Overwrite
        } else {
            SinkWriteMode::ErrorIfExists
        };
        let resolve_format =
            |empty_fallback: SinkFormat| -> exn::Result<SinkFormat, SqlError> {
                if ct.iceberg {
                    return Ok(SinkFormat::Iceberg);
                }
                match &ct.file_format {
                    None if goose_default => Ok(SinkFormat::Goose),
                    None => Ok(empty_fallback),
                    Some(FileFormat::PARQUET) => Ok(SinkFormat::Parquet),
                    Some(other) => Ok(SinkFormat::from_str_or_custom(&other.to_string())
                        .map_err(SqlError::from)?),
                }
            };

        if let Some(query) = &ct.query {
            let mut etl_opts = EtlOptionBuilder {
                format: resolve_format(SinkFormat::Parquet)?,
                format_explicit: ct.iceberg || ct.file_format.is_some(),
                write_mode,
                location,
                partition_by: match &ct.hive_distribution {
                    HiveDistributionStyle::PARTITIONED { columns } => {
                        columns.iter().map(|col| col.name.clone()).collect()
                    }
                    _ => Vec::new(),
                },
                options: SinkOptions::default(),
                column_overrides: Vec::new(),
                unknown_options: Default::default(),
            };
            apply_create_table_clauses(ct, &mut etl_opts)?;
            self.validate_registered_format(&etl_opts.format)?;
            if ct.if_not_exists && already_exists {
                return Ok(SqlStatement::NoOp {
                    message: format!("Table '{table_name}' already exists; skipped"),
                });
            }

            let input_plan = self.bind_query(query)?;
            let input_plan = align_ctas_columns(input_plan, &ct.columns)?;
            let input_schema = input_plan.schema();
            let spec =
                self.resolve_create_table_sink(table_name, &input_schema, ct.or_replace, etl_opts)?;
            return Ok(SqlStatement::Query(LogicalPlan::Sink {
                input: Box::new(input_plan),
                spec,
            }));
        }

        // Empty schema-only CREATE TABLE (...) DDL.
        if ct.columns.is_empty() {
            exn::bail!(SqlError::invalid_sql(
                "CREATE TABLE requires column definitions or AS <query>"
            ));
        }
        let mut fields = bind_column_defs(&ct.columns)?;
        let mut partition_by = Vec::new();
        if let HiveDistributionStyle::PARTITIONED { columns } = &ct.hive_distribution {
            for col in columns {
                let name = IdentRef::from(&col.name);
                let col_name = if let Some(field) = resolve_partition_col(name, &fields)? {
                    field.name.clone()
                } else {
                    let field = bind_single_column_def(col)?;
                    let name = field.name.clone();
                    fields.push(field);
                    name
                };
                partition_by.push(Ident::with_quote('"', col_name));
            }
        }
        let schema = Schema::new(fields);
        let mut etl_opts = EtlOptionBuilder {
            format: resolve_format(SinkFormat::Iceberg)?,
            format_explicit: ct.iceberg || ct.file_format.is_some(),
            write_mode,
            location,
            partition_by,
            options: SinkOptions::default(),
            column_overrides: Vec::new(),
            unknown_options: Default::default(),
        };
        apply_create_table_clauses(ct, &mut etl_opts)?;

        self.bind_empty_create_table(
            table_name,
            schema,
            ct.if_not_exists,
            already_exists,
            etl_opts,
        )
    }

    fn bind_empty_create_table(
        &self,
        name: String,
        schema: Schema,
        if_not_exists: bool,
        already_exists: bool,
        options: EtlOptionBuilder,
    ) -> exn::Result<SqlStatement, SqlError> {
        self.validate_registered_format(&options.format)?;
        if !matches!(
            options.format,
            SinkFormat::Iceberg | SinkFormat::Goose | SinkFormat::Custom(_)
        ) {
            exn::bail!(SqlError::invalid_sql(
                "Empty CREATE TABLE requires Iceberg, Goose, or a custom format"
            ));
        }
        if if_not_exists && already_exists {
            return Ok(SqlStatement::NoOp {
                message: format!("Table '{name}' already exists; skipped"),
            });
        }
        let or_replace = options.write_mode == SinkWriteMode::Overwrite;
        if !or_replace && already_exists {
            exn::bail!(SqlError::invalid_sql(format!(
                "Table '{name}' already exists"
            )));
        }
        let format_version = options.options.format_version.unwrap_or(3);
        let spec = self.resolve_create_table_sink(name.clone(), &schema, or_replace, options)?;
        Ok(SqlStatement::CreateTable {
            name,
            temporary: false,
            schema,
            partition_by: spec.partition_by,
            location: spec.target_path,
            format: spec.format,
            format_version,
            options: spec.options,
            or_replace,
            if_not_exists,
        })
    }

    fn resolve_create_table_sink(
        &self,
        table_name: String,
        schema: &Schema,
        or_replace: bool,
        mut opts: EtlOptionBuilder,
    ) -> exn::Result<SinkSpec, SqlError> {
        opts.resolve_columns(schema)?;
        let target_path = self.resolve_ctas_path(
            &table_name,
            opts.location,
            or_replace || opts.write_mode == SinkWriteMode::Overwrite,
            opts.write_mode,
        )?;
        validate_goose_sink(
            &opts.format,
            &target_path,
            &opts.partition_by,
            &opts.options,
        )?;
        let partition_by =
            normalize_partition_cols(opts.partition_by.iter().map(IdentRef::from), schema)?;
        Ok(SinkSpec {
            target_path,
            table_name: Some(table_name),
            format: opts.format,
            write_mode: opts.write_mode,
            partition_by,
            options: opts.options,
        })
    }

    pub(super) fn validate_registered_format(
        &self,
        format: &SinkFormat,
    ) -> exn::Result<(), SqlError> {
        if let Some(driver) = format
            .custom_driver()
            .filter(|driver| !self.provider.has_custom_format(driver))
        {
            exn::bail!(SqlError::invalid_sql(format!(
                "Unregistered format driver '{driver}'"
            )));
        }
        Ok(())
    }

    fn use_goose_default(&self, name: &str, location: Option<&str>) -> bool {
        match location {
            Some(location) => infer_copy_format_from_target(location) == SinkFormat::Goose,
            None => self.provider.default_table_format_for(name) == Some(SinkFormat::Goose),
        }
    }

    fn bind_create_temp_table(
        &mut self,
        ct: &CreateTable,
        name: String,
        exists: bool,
        has_location: bool,
    ) -> exn::Result<SqlStatement, SqlError> {
        if has_location
            || ct.file_format.is_some()
            || ct.iceberg
            || ct.hive_formats.as_ref().is_some_and(|formats| {
                formats.storage.is_some()
                    || formats.row_format.is_some()
                    || formats.serde_properties.is_some()
            })
            || !matches!(ct.hive_distribution, HiveDistributionStyle::NONE)
            || !matches!(ct.table_options, CreateTableOptions::None)
        {
            exn::bail!(SqlError::invalid_sql(
                "TEMP tables do not support LOCATION, USING, storage options, or PARTITIONED BY"
            ));
        }
        if ct.if_not_exists && exists {
            return Ok(SqlStatement::NoOp {
                message: format!("Table '{name}' already exists; skipped"),
            });
        }
        if exists && !ct.or_replace {
            exn::bail!(SqlError::invalid_sql(format!(
                "Table '{name}' already exists"
            )));
        }
        let location = format!("memory://{name}");
        let format = SinkFormat::Memory;
        if let Some(query) = &ct.query {
            let input = self.bind_query(query)?;
            let input = align_ctas_columns(input, &ct.columns)?;
            let mode = if ct.or_replace {
                SinkWriteMode::Overwrite
            } else {
                SinkWriteMode::ErrorIfExists
            };
            let mut spec = SinkSpec::new(location, format, mode);
            spec.table_name = Some(name);
            return Ok(SqlStatement::Query(LogicalPlan::Sink {
                input: Box::new(input),
                spec,
            }));
        }
        if ct.columns.is_empty() {
            exn::bail!(SqlError::invalid_sql(
                "CREATE TEMP TABLE requires column definitions or AS <query>"
            ));
        }
        Ok(SqlStatement::CreateTable {
            name,
            temporary: true,
            schema: Schema::new(bind_column_defs(&ct.columns)?),
            partition_by: Vec::new(),
            location,
            format,
            format_version: 0,
            options: SinkOptions::default(),
            or_replace: ct.or_replace,
            if_not_exists: ct.if_not_exists,
        })
    }

    fn schema_for_etl(
        &self,
        name: &str,
        folded: &str,
    ) -> exn::Result<Option<(String, Schema)>, SqlError> {
        lookup_catalog_name(name, folded, |candidate| {
            self.provider.table_schema_checked(candidate)
        })
    }

    fn resolve_ctas_path(
        &self,
        table_name: &str,
        location: Option<String>,
        replace: bool,
        write_mode: SinkWriteMode,
    ) -> exn::Result<String, SqlError> {
        if write_mode == SinkWriteMode::ErrorIfExists
            && self.provider.catalog_table_exists(table_name)?
        {
            exn::bail!(SqlError::invalid_sql(format!(
                "Table '{table_name}' already exists"
            )));
        }
        if let Some(path) = location.filter(|path| !path.trim().is_empty()) {
            return Ok(path);
        }
        // A warehouse name supplies one child component. Explicit locations are
        // resolved separately by commands that allow caller-selected destinations.
        if table_name == "." || table_name == ".." || table_name.contains(['/', '\\', ':', '\0']) {
            exn::bail!(SqlError::invalid_sql(
                "Invalid table name for an implicit warehouse path"
            ));
        }
        let prior_target = if replace {
            self.provider
                .sink_target_checked(table_name)?
                .map(|target| target.path)
        } else {
            None
        };
        prior_target
            .or_else(|| self.provider.default_table_location(table_name))
            .ok_or_else(|| {
                exn::Exn::new(SqlError::invalid_sql(format!(
                    "CREATE TABLE '{table_name}' needs a storage target. Open goose <file.goose>, configure --warehouse <dir>, specify LOCATION '<path>', or use CREATE TEMP TABLE"
                )))
            })
    }

    pub(super) fn bind_insert(&mut self, ins: &Insert) -> exn::Result<LogicalPlan, SqlError> {
        if ins.replace_into
            || ins.ignore
            || ins.or.is_some()
            || ins.on.is_some()
            || ins.partitioned.is_some()
            || ins.returning.is_some()
            || ins.by_name
            || ins.output.is_some()
            || ins.overriding.is_some()
        {
            exn::bail!(SqlError::invalid_sql("Unsupported INSERT modifier"));
        }
        let TableObject::TableName(name) = &ins.table else {
            exn::bail!(SqlError::invalid_sql(format!(
                "Unsupported INSERT target: {}",
                ins.table
            )));
        };
        let table_name = self.resolve_table_reference(name)?;
        let target = self.resolve_insert_target(&table_name)?;

        let Some(source_query) = &ins.source else {
            exn::bail!(SqlError::invalid_sql(
                "INSERT requires a source query or VALUES clause"
            ));
        };
        let input_plan = self.bind_query(source_query)?;
        let write_mode = if ins.overwrite {
            SinkWriteMode::Overwrite
        } else {
            SinkWriteMode::Append
        };

        self.plan_insert_into(table_name, target, input_plan, &ins.columns, write_mode)
    }

    fn resolve_insert_target(&self, name: &str) -> exn::Result<SinkTableTarget, SqlError> {
        self.provider.validate_table_write(name, false)?;
        if let Some(target) = self.provider.sink_target_checked(name)? {
            self.validate_registered_format(&target.format)?;
            return Ok(target);
        }
        if self.provider.catalog_table_exists(name)? {
            exn::bail!(SqlError::invalid_sql(format!(
                "Table '{name}' does not have a writable sink target"
            )));
        }
        exn::bail!(SqlError::table_not_found(
            self.provider.missing_table_message(name)
        ));
    }

    fn plan_insert_into(
        &self,
        table_name: String,
        target: SinkTableTarget,
        mut input_plan: LogicalPlan,
        columns: &[ObjectName],
        write_mode: SinkWriteMode,
    ) -> exn::Result<LogicalPlan, SqlError> {
        if let Some(target_schema) = self.provider.table_schema_checked(&table_name)? {
            input_plan = align_insert_source(input_plan, &table_name, columns, &target_schema)?;
        }
        let normalized_parts = normalize_partition_cols(
            target.partition_by.iter().map(|value| IdentRef {
                value,
                quoted: true,
            }),
            &input_plan.schema(),
        )?;

        Ok(LogicalPlan::Sink {
            input: Box::new(input_plan),
            spec: SinkSpec {
                target_path: target.path,
                table_name: Some(table_name),
                format: target.format,
                write_mode,
                partition_by: normalized_parts,
                options: target.options,
            },
        })
    }

    pub(super) fn bind_custom_etl(
        &mut self,
        etl: CustomEtl,
    ) -> exn::Result<SqlStatement, SqlError> {
        let ParsedCopy {
            source,
            target_path,
            mut options,
            explain,
        } = match etl {
            CustomEtl::Statement(statement) => return self.bind_statement_inner(&statement),
            CustomEtl::Copy(copy) => *copy,
            CustomEtl::CopyFrom(copy) => return self.bind_copy_from(*copy),
        };
        self.validate_registered_format(&options.format)?;
        let input = match source {
            CopySource::Query(query) => self.bind_query(&query)?,
            CopySource::Table { name, folded } => {
                let (table, schema) = self.schema_for_etl(&name, &folded)?.ok_or_else(|| {
                    SqlError::table_not_found(self.provider.missing_table_message(&name))
                })?;
                LogicalPlan::TableScan(TableScanSpec::new(table, schema.with_global_ids()))
            }
        };
        options.resolve_columns(&input.schema())?;
        let partition_by = normalize_partition_cols(
            options.partition_by.iter().map(IdentRef::from),
            &input.schema(),
        )?;

        let plan = LogicalPlan::Sink {
            input: Box::new(input),
            spec: SinkSpec {
                target_path,
                table_name: None,
                format: options.format,
                write_mode: options.write_mode,
                partition_by,
                options: options.options,
            },
        };
        Ok(match explain {
            Some((analyze, verbose)) => SqlStatement::Explain {
                plan,
                analyze,
                verbose,
            },
            None => SqlStatement::Query(plan),
        })
    }

    fn bind_copy_from(&self, copy: ParsedCopyFrom) -> exn::Result<SqlStatement, SqlError> {
        self.validate_registered_format(&copy.format)?;
        let table_name = self.resolve_table_reference_parts(copy.name, copy.folded)?;
        let target = self.resolve_insert_target(&table_name)?;
        self.provider.validate_source_read()?;
        let source = custom_scan_uri(copy.format.as_str(), &copy.location, &copy.options)?;
        let schema = self
            .provider
            .table_schema_checked(&source)?
            .ok_or_else(|| SqlError::table_not_found("Could not resolve COPY FROM source"))?;
        let input = LogicalPlan::TableScan(TableScanSpec::new(source, schema.with_global_ids()));
        let plan = self.plan_insert_into(table_name, target, input, &[], SinkWriteMode::Append)?;
        Ok(match copy.explain {
            Some((analyze, verbose)) => SqlStatement::Explain {
                plan,
                analyze,
                verbose,
            },
            None => SqlStatement::Query(plan),
        })
    }

    pub(super) fn bind_ctas_fallback(
        &mut self,
        create: ParsedCreate,
    ) -> exn::Result<SqlStatement, SqlError> {
        let ParsedCreate {
            temporary,
            table_name,
            source,
            mut options,
            or_replace,
            if_not_exists,
            explain,
        } = create;
        self.provider.validate_table_write(&table_name, temporary)?;
        if !temporary
            && !options.format_explicit
            && self.use_goose_default(&table_name, options.location.as_deref())
        {
            options.format = SinkFormat::Goose;
        }
        options.finish_format_options("CREATE TABLE")?;
        let already_exists = self.provider.catalog_table_exists(&table_name)?;
        if temporary && if_not_exists && already_exists && explain.is_none() {
            return Ok(SqlStatement::NoOp {
                message: format!("Table '{table_name}' already exists; skipped"),
            });
        }
        if temporary && already_exists && !or_replace && !if_not_exists {
            exn::bail!(SqlError::invalid_sql(format!(
                "Table '{table_name}' already exists"
            )));
        }
        let (query, declared) = match source {
            CreateSource::Columns(schema) if temporary => {
                return Ok(SqlStatement::CreateTable {
                    location: format!("memory://{table_name}"),
                    name: table_name,
                    temporary,
                    schema,
                    partition_by: Vec::new(),
                    format: SinkFormat::Memory,
                    format_version: 0,
                    options: SinkOptions::default(),
                    or_replace,
                    if_not_exists,
                });
            }
            CreateSource::Columns(schema) => {
                return self.bind_empty_create_table(
                    table_name,
                    schema,
                    if_not_exists,
                    already_exists,
                    options,
                );
            }
            CreateSource::Query(query, declared) => (query, declared),
        };
        self.validate_registered_format(&options.format)?;
        if if_not_exists && already_exists {
            if explain.is_some() {
                exn::bail!(SqlError::invalid_sql(
                    "EXPLAIN on skipped CTAS IF NOT EXISTS is not supported"
                ));
            }
            return Ok(SqlStatement::NoOp {
                message: format!("Table '{table_name}' already exists; skipped"),
            });
        }
        let input = self.bind_query(&query)?;
        let input = if let Some(schema) = declared {
            align_ctas_schema(input, &schema)?
        } else {
            input
        };
        let spec = if temporary {
            let mut spec = SinkSpec::new(
                format!("memory://{table_name}"),
                SinkFormat::Memory,
                options.write_mode,
            );
            spec.table_name = Some(table_name);
            spec
        } else {
            self.resolve_create_table_sink(table_name, &input.schema(), or_replace, options)?
        };
        let plan = LogicalPlan::Sink {
            input: Box::new(input),
            spec,
        };
        Ok(match explain {
            Some((analyze, verbose)) => SqlStatement::Explain {
                plan,
                verbose,
                analyze,
            },
            None => SqlStatement::Query(plan),
        })
    }
}

fn lookup_catalog_name<T>(
    name: &str,
    folded: &str,
    lookup: impl Fn(&str) -> exn::Result<Option<T>, SqlError>,
) -> exn::Result<Option<(String, T)>, SqlError> {
    if let Some(found) = lookup(name)? {
        return Ok(Some((name.to_owned(), found)));
    }
    if folded == name {
        return Ok(None);
    }
    Ok(lookup(folded)?.map(|found| (folded.to_owned(), found)))
}

fn align_ctas_columns(
    input: LogicalPlan,
    columns: &[ColumnDef],
) -> exn::Result<LogicalPlan, SqlError> {
    if columns.is_empty() {
        return Ok(input);
    }
    align_ctas_schema(input, &Schema::new(bind_column_defs(columns)?))
}

fn align_ctas_schema(input: LogicalPlan, schema: &Schema) -> exn::Result<LogicalPlan, SqlError> {
    let source = input.schema();
    if source.len() != schema.len() {
        exn::bail!(SqlError::invalid_sql(format!(
            "CTAS declares {} columns but query produces {}",
            schema.len(),
            source.len()
        )));
    }
    let exprs = source
        .fields
        .iter()
        .zip(&schema.fields)
        .map(|(from, to)| align_expr_to_field(goose_ir::col_ref(from), &from.data_type, to))
        .collect();
    Ok(LogicalPlan::Project {
        input: Box::new(input),
        exprs,
        schema: schema.with_global_ids(),
    })
}

fn align_insert_source(
    input_plan: LogicalPlan,
    table_name: &str,
    columns: &[ObjectName],
    target_schema: &Schema,
) -> exn::Result<LogicalPlan, SqlError> {
    let src_schema = input_plan.schema();
    let positions: Vec<usize> = if !columns.is_empty() {
        if columns.len() != src_schema.len() {
            exn::bail!(SqlError::invalid_sql(format!(
                "INSERT column list has {} columns but source query produces {}",
                columns.len(),
                src_schema.len()
            )));
        }
        if columns.len() != target_schema.len() {
            exn::bail!(SqlError::invalid_sql(format!(
                "INSERT into '{table_name}' must supply all {} target columns (got {})",
                target_schema.len(),
                columns.len()
            )));
        }
        let mut positions = vec![usize::MAX; target_schema.len()];
        for (source, name) in columns.iter().enumerate() {
            let parts = ident_parts(name);
            let [name] = parts.as_slice() else {
                exn::bail!(SqlError::invalid_sql(
                    "INSERT requires unqualified column names"
                ));
            };
            let mut matches = target_schema
                .fields
                .iter()
                .enumerate()
                .filter(|(_, field)| name.matches(&field.name));
            let Some((target, _)) = matches.next() else {
                exn::bail!(SqlError::invalid_sql(format!(
                    "Unknown INSERT target column '{}'",
                    name.value
                )));
            };
            if matches.next().is_some() || positions[target] != usize::MAX {
                exn::bail!(SqlError::ambiguous_column(format!(
                    "Ambiguous INSERT target column '{}'",
                    name.value
                )));
            }
            positions[target] = source;
        }
        positions
    } else {
        if src_schema.len() != target_schema.len() {
            exn::bail!(SqlError::invalid_sql(format!(
                "INSERT into '{table_name}' column count mismatch: target has {} columns, source produces {}",
                target_schema.len(),
                src_schema.len()
            )));
        }
        let needs_align = src_schema
            .fields
            .iter()
            .zip(&target_schema.fields)
            .any(|(sf, tf)| {
                sf.name != tf.name || sf.data_type != tf.data_type || sf.nullable != tf.nullable
            });
        if !needs_align {
            return Ok(input_plan);
        }
        (0..target_schema.len()).collect()
    };

    let mut exprs = Vec::with_capacity(target_schema.len());
    let mut fields = Vec::with_capacity(target_schema.len());
    for (pos, tf) in positions.into_iter().zip(&target_schema.fields) {
        let sf = &src_schema.fields[pos];
        exprs.push(align_expr_to_field(
            goose_ir::col_ref(sf),
            &sf.data_type,
            tf,
        ));
        fields.push(tf.clone().with_id(goose_ir::next_column_id()));
    }
    Ok(LogicalPlan::Project {
        input: Box::new(input_plan),
        exprs,
        schema: Schema::new(fields),
    })
}

pub(super) fn bind_column_defs(columns: &[ColumnDef]) -> exn::Result<Vec<Field>, SqlError> {
    let mut fields = Vec::with_capacity(columns.len());
    for col in columns {
        let field = bind_single_column_def(col)?;
        if fields.iter().any(|other: &Field| other.name == field.name) {
            exn::bail!(SqlError::invalid_sql(format!(
                "Duplicate column name '{}' in CREATE TABLE",
                field.name
            )));
        }
        fields.push(field);
    }
    Ok(fields)
}

fn bind_single_column_def(col: &ColumnDef) -> exn::Result<Field, SqlError> {
    let dt = bind_data_type(&col.data_type)?;
    let mut nullable = true;
    for opt in &col.options {
        match opt.option {
            ColumnOption::NotNull => nullable = false,
            ColumnOption::Null => nullable = true,
            _ => {
                exn::bail!(SqlError::invalid_sql(format!(
                    "Unsupported column option '{}' on column '{}'",
                    opt.option, col.name.value
                )));
            }
        }
    }
    Ok(Field::new(declared_name(&col.name), dt, nullable))
}

fn align_expr_to_field(expr: Expr, src_type: &DataType, target: &Field) -> Expr {
    let typed = if *src_type != target.data_type {
        cast(expr, target.data_type.clone())
    } else {
        expr
    };
    alias_if_renamed(typed, &target.name)
}
