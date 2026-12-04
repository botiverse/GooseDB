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

use super::*;

impl Grammar<'_> {
    pub(super) fn query(&mut self) -> Result<Query> {
        self.nested(|p| {
            let with = if p.eat("WITH") {
                let recursive = p.eat("RECURSIVE");
                let cte_tables = p.list(|p| {
                    let alias = p.alias(false)?;
                    p.expect("AS")?;
                    if p.eat("NOT") {
                        p.expect("MATERIALIZED")?;
                    } else {
                        p.eat("MATERIALIZED");
                    }
                    p.expect("(")?;
                    let query = Box::new(p.query()?);
                    p.expect(")")?;
                    Ok(Cte {
                        alias,
                        query,
                        from: None,
                        materialized: None,
                        closing_paren_token: AttachedToken::empty(),
                    })
                })?;
                Some(With {
                    recursive,
                    cte_tables,
                    with_token: AttachedToken::empty(),
                })
            } else {
                None
            };
            let body = p.set_expr(0)?;
            let mut query = bare_query(body);
            query.with = with;
            if p.eat("ORDER") {
                p.expect("BY")?;
                query.order_by = Some(OrderBy {
                    kind: if p.eat("ALL") {
                        OrderByKind::All(p.order_options()?)
                    } else {
                        OrderByKind::Expressions(p.clause_list(Self::order)?)
                    },
                    interpolate: None,
                })
            }
            let limit = if p.eat("LIMIT") {
                if p.eat("ALL") {
                    None
                } else {
                    Some(p.expr()?)
                }
            } else {
                None
            };
            let offset = if p.eat("OFFSET") {
                Some(Offset {
                    value: p.expr()?,
                    rows: if p.eat("ROWS") {
                        OffsetRows::Rows
                    } else if p.eat("ROW") {
                        OffsetRows::Row
                    } else {
                        OffsetRows::None
                    },
                })
            } else {
                None
            };
            if limit.is_some() || offset.is_some() {
                query.limit_clause = Some(LimitClause::LimitOffset {
                    limit,
                    offset,
                    limit_by: vec![],
                })
            }
            if p.eat("FETCH") {
                if !p.eat("FIRST") {
                    p.expect("NEXT")?;
                }
                let quantity = if p.at("ROW") || p.at("ROWS") {
                    None
                } else {
                    Some(p.expr()?)
                };
                let percent = p.eat("PERCENT");
                if !p.eat("ROWS") {
                    p.expect("ROW")?;
                }
                let with_ties = p.eat("WITH");
                if with_ties {
                    p.expect("TIES")?;
                } else {
                    p.expect("ONLY")?;
                }
                query.fetch = Some(Fetch {
                    with_ties,
                    percent,
                    quantity,
                });
            }
            Ok(query)
        })
    }
    fn set_expr(&mut self, min: u8) -> Result<SetExpr> {
        let mut left = if self.eat("SELECT") {
            SetExpr::Select(Box::new(self.select(None)?))
        } else if self.eat("FROM") {
            let from = self.list(Self::joined)?;
            SetExpr::Select(Box::new(self.select(Some(from))?))
        } else if self.eat("VALUES") {
            let rows = self.list(|p| {
                p.expect("(")?;
                let row = p.list(Self::expr)?;
                p.expect(")")?;
                Ok(Parens::with_empty_span(row))
            })?;
            SetExpr::Values(Values {
                explicit_row: false,
                value_keyword: false,
                rows,
            })
        } else if self.eat("(") {
            let q = self.query()?;
            self.expect(")")?;
            SetExpr::Query(Box::new(q))
        } else {
            return Err(self.error("Expected SELECT, VALUES or a subquery"));
        };
        loop {
            let (prec, op) = if self.at("UNION") {
                (1, SetOperator::Union)
            } else if self.at("EXCEPT") {
                (1, SetOperator::Except)
            } else if self.at("INTERSECT") {
                (2, SetOperator::Intersect)
            } else {
                break;
            };
            if prec < min {
                break;
            }
            self.pos += 1;
            let set_quantifier = if self.eat("ALL") {
                SetQuantifier::All
            } else if self.eat("DISTINCT") {
                SetQuantifier::Distinct
            } else {
                SetQuantifier::None
            };
            let set_quantifier = if self.eat("BY") {
                self.expect("NAME")?;
                match set_quantifier {
                    SetQuantifier::All => SetQuantifier::AllByName,
                    SetQuantifier::Distinct => SetQuantifier::DistinctByName,
                    _ => SetQuantifier::ByName,
                }
            } else {
                set_quantifier
            };
            let right = self.set_expr(prec + 1)?;
            left = SetExpr::SetOperation {
                left: Box::new(left),
                op,
                set_quantifier,
                right: Box::new(right),
            };
        }
        Ok(left)
    }
    fn select(&mut self, first_from: Option<Vec<TableWithJoins>>) -> Result<Select> {
        let flavor = if first_from.is_none() {
            SelectFlavor::Standard
        } else if self.eat("SELECT") {
            SelectFlavor::FromFirst
        } else {
            SelectFlavor::FromFirstNoSelect
        };
        let distinct = if self.eat("DISTINCT") {
            Some(if self.eat("ON") {
                self.expect("(")?;
                let items = self.list(Self::expr)?;
                self.expect(")")?;
                Distinct::On(items)
            } else {
                Distinct::Distinct
            })
        } else if self.eat("ALL") {
            Some(Distinct::All)
        } else {
            None
        };
        let projection = if flavor == SelectFlavor::FromFirstNoSelect {
            vec![]
        } else {
            self.clause_list(Self::item)?
        };
        let from = if let Some(from) = first_from {
            from
        } else if self.eat("FROM") {
            self.list(Self::joined)?
        } else {
            vec![]
        };
        let selection = if self.eat("WHERE") {
            Some(self.expr()?)
        } else {
            None
        };
        let group_by = if self.eat("GROUP") {
            self.expect("BY")?;
            if self.eat("ALL") {
                GroupByExpr::All(vec![])
            } else {
                GroupByExpr::Expressions(self.clause_list(Self::group_key)?, vec![])
            }
        } else {
            GroupByExpr::Expressions(vec![], vec![])
        };
        let having = if self.eat("HAVING") {
            Some(self.expr()?)
        } else {
            None
        };
        let named_window = if self.eat("WINDOW") {
            self.list(|p| {
                let name = p.ident()?;
                p.expect("AS")?;
                let value = match p.window()? {
                    WindowType::WindowSpec(spec) => NamedWindowExpr::WindowSpec(spec),
                    WindowType::NamedWindow(name) => NamedWindowExpr::NamedWindow(name),
                };
                Ok(NamedWindowDefinition(name, value))
            })?
        } else {
            vec![]
        };
        let qualify = if self.eat("QUALIFY") {
            Some(self.expr()?)
        } else {
            None
        };
        Ok(Select {
            projection,
            from,
            selection,
            group_by,
            having,
            distinct,
            qualify,
            select_token: AttachedToken::empty(),
            optimizer_hints: vec![],
            select_modifiers: None,
            top: None,
            top_before_distinct: false,
            exclude: None,
            into: None,
            lateral_views: vec![],
            prewhere: None,
            connect_by: vec![],
            cluster_by: vec![],
            distribute_by: vec![],
            sort_by: vec![],
            window_before_qualify: !named_window.is_empty(),
            named_window,
            value_table_mode: None,
            flavor,
        })
    }
    pub(super) fn item(&mut self) -> Result<SelectItem> {
        if self.eat("*") {
            return Ok(SelectItem::Wildcard(self.wildcard_options()?));
        }
        let start = self.pos;
        if self
            .peek()
            .is_some_and(|t| matches!(t.kind, Kind::Word | Kind::Identifier))
        {
            let names = self.name()?;
            if self.eat(".") && self.eat("*") {
                return Ok(SelectItem::QualifiedWildcard(
                    SelectItemQualifiedWildcardKind::ObjectName(names.into()),
                    self.wildcard_options()?,
                ));
            }
            self.pos = start;
        }
        let expr = self.expr()?;
        if self.eat("AS") || self.can_alias() {
            Ok(SelectItem::ExprWithAlias {
                expr,
                alias: self.ident()?,
            })
        } else {
            Ok(SelectItem::UnnamedExpr(expr))
        }
    }
    fn wildcard_options(&mut self) -> Result<WildcardAdditionalOptions> {
        let mut opts = WildcardAdditionalOptions::default();
        if self.eat("ILIKE") {
            let t = self
                .peek()
                .filter(|t| t.kind == Kind::String)
                .ok_or_else(|| self.error("Expected ILIKE pattern"))?;
            self.pos += 1;
            opts.opt_ilike = Some(IlikeSelectItem { pattern: t.value() });
        }
        if self.eat("EXCLUDE") {
            opts.opt_exclude = Some(if self.eat("(") {
                let names = self.list(|p| p.name().map(ObjectName::from))?;
                self.expect(")")?;
                ExcludeSelectItem::Multiple(names)
            } else {
                ExcludeSelectItem::Single(self.name()?.into())
            });
        }
        if self.at("EXCEPT")
            && self.tokens.get(self.pos + 1).is_some_and(|t| t.text == "(")
            && self.tokens.get(self.pos + 2).is_some_and(|t| {
                !t.word("SELECT") && !t.word("WITH") && !t.word("VALUES") && t.text != "("
            })
        {
            self.pos += 2;
            let first_element = self.ident()?;
            let mut additional_elements = vec![];
            while self.eat(",") {
                additional_elements.push(self.ident()?);
            }
            self.expect(")")?;
            opts.opt_except = Some(ExceptSelectItem {
                first_element,
                additional_elements,
            });
        }
        if self.eat("REPLACE") {
            self.expect("(")?;
            let items = self.list(|p| {
                let expr = p.expr()?;
                let as_keyword = p.eat("AS");
                let column_name = p.ident()?;
                Ok(Box::new(ReplaceSelectElement {
                    expr,
                    as_keyword,
                    column_name,
                }))
            })?;
            self.expect(")")?;
            opts.opt_replace = Some(ReplaceSelectItem { items });
        }
        if self.eat("RENAME") {
            let rename = |p: &mut Self| {
                let ident = p.ident()?;
                p.expect("AS")?;
                Ok(IdentWithAlias {
                    ident,
                    alias: p.ident()?,
                })
            };
            opts.opt_rename = Some(if self.eat("(") {
                let names = self.list(rename)?;
                self.expect(")")?;
                RenameSelectItem::Multiple(names)
            } else {
                RenameSelectItem::Single(rename(self)?)
            });
        }
        Ok(opts)
    }
    pub(super) fn can_alias(&self) -> bool {
        let Some(t) = self.peek() else { return false };
        t.kind == Kind::Identifier
            || (t.kind == Kind::Word
                && ![
                    "AS",
                    "FROM",
                    "WHERE",
                    "GROUP",
                    "HAVING",
                    "QUALIFY",
                    "WINDOW",
                    "ORDER",
                    "LIMIT",
                    "OFFSET",
                    "FETCH",
                    "UNION",
                    "INTERSECT",
                    "EXCEPT",
                    "JOIN",
                    "INNER",
                    "LEFT",
                    "RIGHT",
                    "FULL",
                    "CROSS",
                    "SEMI",
                    "ANTI",
                    "ASOF",
                    "ON",
                    "USING",
                    "TABLESAMPLE",
                    "VERSION",
                    "FOR",
                    "WITH",
                    "INTO",
                    "FILTER",
                    "OVER",
                    "ASC",
                    "DESC",
                    "NULLS",
                    "PARTITION",
                    "SETTINGS",
                    "FORMAT",
                    "MATCH_CONDITION",
                    "PIVOT",
                    "UNPIVOT",
                    "PREWHERE",
                    "LATERAL",
                    "NATURAL",
                    "CLUSTER",
                    "DISTRIBUTE",
                    "SORT",
                    "CONNECT",
                    "RETURNING",
                    "EXCLUDE",
                    "REPLACE",
                    "RENAME",
                    "SELECT",
                    "INCLUDE",
                    "FOR",
                    "REPEATABLE",
                    "WITHIN",
                    "END",
                    "WHEN",
                    "ELSE",
                    "THEN",
                ]
                .iter()
                .any(|kw| t.word(kw)))
    }
    fn alias(&mut self, explicit: bool) -> Result<TableAlias> {
        let name = self.ident()?;
        let columns = if self.eat("(") {
            let cols = self.list(|p| {
                Ok(TableAliasColumnDef {
                    name: p.ident()?,
                    data_type: None,
                })
            })?;
            self.expect(")")?;
            cols
        } else {
            vec![]
        };
        Ok(TableAlias {
            explicit,
            name,
            columns,
            at: None,
        })
    }
    fn opt_alias(&mut self) -> Result<Option<TableAlias>> {
        let explicit = self.eat("AS");
        if explicit || self.can_alias() {
            self.alias(explicit).map(Some)
        } else {
            Ok(None)
        }
    }
    fn starts_parenthesized_set(&self) -> bool {
        if !self.at("(") {
            return false;
        }
        let mut depth = 0;
        for (i, token) in self.tokens[self.pos..].iter().enumerate() {
            match token.text {
                "(" => depth += 1,
                ")" => {
                    depth -= 1;
                    if depth == 0 {
                        return self.tokens.get(self.pos + i + 1).is_some_and(|t| {
                            ["EXCEPT", "INTERSECT", "UNION"].iter().any(|k| t.word(k))
                        });
                    }
                }
                _ => {}
            }
        }
        false
    }
    fn primary_relation(&mut self) -> Result<TableFactor> {
        let lateral = self.eat("LATERAL");
        if lateral && !self.at("(") && !self.at("UNNEST") {
            return Err(self.error("Expected a lateral subquery or UNNEST"));
        }
        if self.eat("(") {
            if self.query_start() || self.starts_parenthesized_set() {
                let subquery = Box::new(self.query()?);
                self.expect(")")?;
                return Ok(TableFactor::Derived {
                    lateral,
                    subquery,
                    alias: self.opt_alias()?,
                    sample: None,
                });
            }
            let table_with_joins = Box::new(self.nested(Self::joined)?);
            self.expect(")")?;
            return Ok(TableFactor::NestedJoin {
                table_with_joins,
                alias: self.opt_alias()?,
            });
        }
        if self.eat("UNNEST") {
            self.expect("(")?;
            let array_exprs = self.list(Self::expr)?;
            self.expect(")")?;
            let with_ordinality = self.eat("WITH");
            if with_ordinality {
                self.expect("ORDINALITY")?
            }
            let alias = self.opt_alias()?;
            return Ok(TableFactor::UNNEST {
                alias,
                array_exprs,
                with_ordinality,
                with_offset: false,
                with_offset_alias: None,
            });
        }
        let mut name: ObjectName = if let Some(t) = self
            .peek()
            .filter(|t| t.kind == Kind::String && t.text.starts_with('\''))
        {
            self.pos += 1;
            Ident::with_quote('\'', t.value()).into()
        } else {
            self.name()?.into()
        };
        let mut args = if self.eat("(") {
            Some(TableFunctionArgs {
                args: if self.eat(")") {
                    vec![]
                } else {
                    let args = self.list(Self::function_argument)?;
                    self.expect(")")?;
                    args
                },
                settings: None,
            })
        } else {
            None
        };
        if self.eat("VERSION") {
            self.expect("AS")?;
            self.expect("OF")?;
            let id = self.value()?.filter(|v|matches!(&v.value,Value::Number(s,_) if s.bytes().all(|b|b.is_ascii_digit()))).ok_or_else(|| self.error("Expected an Iceberg snapshot ID"))?;
            let named = |expr| FunctionArg::Unnamed(FunctionArgExpr::Expr(expr));
            if let Some(args) = args.as_mut() {
                if !["read_iceberg", "iceberg_scan"]
                    .iter()
                    .any(|n| name.to_string().eq_ignore_ascii_case(n))
                {
                    return Err(self.error("VERSION AS OF requires Iceberg"));
                }
                args.args.push(named(Expr::BinaryOp {
                    left: Box::new(Expr::Identifier(Ident::new("snapshot_id"))),
                    op: BinaryOperator::Eq,
                    right: Box::new(Expr::Value(id)),
                }));
            } else {
                let mut parts: Vec<_> = name
                    .0
                    .into_iter()
                    .filter_map(|p| p.as_ident().cloned())
                    .collect();
                let target = if parts.len() == 1 {
                    let part = parts.pop().unwrap();
                    if part.quote_style == Some('\'') {
                        name = Ident::new("read_iceberg").into();
                        Expr::Value(Value::SingleQuotedString(part.value).into())
                    } else {
                        name = Ident::new("iceberg_snapshot").into();
                        Expr::Identifier(part)
                    }
                } else {
                    name = Ident::new("iceberg_snapshot").into();
                    Expr::CompoundIdentifier(parts)
                };
                args = Some(TableFunctionArgs {
                    args: vec![named(target), named(Expr::Value(id))],
                    settings: None,
                });
            }
        }
        Ok(TableFactor::Table {
            name,
            args,
            alias: self.opt_alias()?,
            with_hints: vec![],
            version: None,
            with_ordinality: false,
            partitions: vec![],
            json_path: None,
            sample: None,
            index_directives: vec![],
            inheritance: None,
        })
    }
    fn aliased_expr(&mut self) -> Result<ExprWithAlias> {
        let expr = self.expr()?;
        let alias = if self.eat("AS") || self.can_alias() {
            Some(self.ident()?)
        } else {
            None
        };
        Ok(ExprWithAlias { expr, alias })
    }
    fn relation(&mut self) -> Result<TableFactor> {
        let mut relation = self.primary_relation()?;
        if self.eat("TABLESAMPLE") {
            let (alias, sample) = match &mut relation {
                TableFactor::Derived { alias, sample, .. }
                | TableFactor::Table { alias, sample, .. } => (alias, sample),
                _ => return Err(self.error("Expected a table or a subquery before TABLESAMPLE")),
            };
            let name = if self.eat("BERNOULLI") {
                Some(TableSampleMethod::Bernoulli)
            } else if self.eat("SYSTEM") {
                Some(TableSampleMethod::System)
            } else {
                None
            };
            self.expect("(")?;
            let value = self.expr()?;
            let unit = if self.eat("PERCENT") {
                Some(TableSampleUnit::Percent)
            } else if self.eat("ROWS") {
                Some(TableSampleUnit::Rows)
            } else {
                None
            };
            self.expect(")")?;
            let seed = if self.eat("REPEATABLE") {
                self.expect("(")?;
                let value = self
                    .value()?
                    .ok_or_else(|| self.error("Expected sample seed"))?;
                self.expect(")")?;
                Some(TableSampleSeed {
                    modifier: TableSampleSeedModifier::Repeatable,
                    value,
                })
            } else {
                None
            };
            let spec = Box::new(TableSample {
                modifier: TableSampleModifier::TableSample,
                name,
                quantity: Some(TableSampleQuantity {
                    parenthesized: true,
                    value,
                    unit,
                }),
                seed,
                bucket: None,
                offset: None,
            });
            *sample = Some(if alias.is_none() {
                *alias = self.opt_alias()?;
                TableSampleKind::BeforeTableAlias(spec)
            } else {
                TableSampleKind::AfterTableAlias(spec)
            });
        }
        while self.at("PIVOT") || self.at("UNPIVOT") {
            let table = Box::new(relation);
            relation = if self.eat("PIVOT") {
                self.expect("(")?;
                let aggregate_functions = self.list(Self::aliased_expr)?;
                self.expect("FOR")?;
                let value_column = vec![self.prec(6)?];
                self.expect("IN")?;
                self.expect("(")?;
                let value_source = if self.eat("ANY") {
                    let order = if self.eat("ORDER") {
                        self.expect("BY")?;
                        self.list(Self::order)?
                    } else {
                        vec![]
                    };
                    PivotValueSource::Any(order)
                } else if self.query_start() {
                    PivotValueSource::Subquery(Box::new(self.query()?))
                } else {
                    PivotValueSource::List(self.list(Self::aliased_expr)?)
                };
                self.expect(")")?;
                self.expect(")")?;
                TableFactor::Pivot {
                    table,
                    aggregate_functions,
                    value_column,
                    value_source,
                    default_on_null: None,
                    alias: self.opt_alias()?,
                }
            } else {
                self.expect("UNPIVOT")?;
                let null_inclusion = if self.eat("INCLUDE") {
                    self.expect("NULLS")?;
                    Some(NullInclusion::IncludeNulls)
                } else if self.eat("EXCLUDE") {
                    self.expect("NULLS")?;
                    Some(NullInclusion::ExcludeNulls)
                } else {
                    None
                };
                self.expect("(")?;
                let value = self.expr()?;
                self.expect("FOR")?;
                let name = self.ident()?;
                self.expect("IN")?;
                self.expect("(")?;
                let columns = self.list(Self::aliased_expr)?;
                self.expect(")")?;
                self.expect(")")?;
                TableFactor::Unpivot {
                    table,
                    value,
                    name,
                    columns,
                    null_inclusion,
                    alias: self.opt_alias()?,
                }
            };
        }
        Ok(relation)
    }
    fn asof_join(&mut self) -> Result<Join> {
        let prefixed_left = self.eat("LEFT");
        if prefixed_left {
            self.eat("OUTER");
        }
        self.expect("ASOF")?;
        let left = prefixed_left || self.eat("LEFT");
        let explicit = left || self.eat("INNER");
        if left {
            self.eat("OUTER");
        }
        self.expect("JOIN")?;
        let relation = self.relation()?;
        let condition = if self.eat("MATCH_CONDITION") {
            self.expect("(")?;
            let expr = self.expr()?;
            self.expect(")")?;
            Some(expr)
        } else {
            None
        };
        let on = if self.eat("ON") {
            Some(self.expr()?)
        } else {
            None
        };
        let (match_condition, constraint) = match (condition, on) {
            (Some(condition), on) if !explicit => (
                condition,
                on.map_or(JoinConstraint::None, JoinConstraint::On),
            ),
            (condition, on) => {
                let expr = match (condition, on) {
                    (Some(c), Some(o)) => Expr::BinaryOp {
                        left: Box::new(c),
                        op: BinaryOperator::And,
                        right: Box::new(o),
                    },
                    (Some(c), None) | (None, Some(c)) => c,
                    _ => return Err(self.error("ASOF requires a match condition")),
                };
                (
                    Expr::Value(Value::Boolean(left).into()),
                    JoinConstraint::On(expr),
                )
            }
        };
        Ok(Join {
            relation,
            global: false,
            join_operator: JoinOperator::AsOf {
                match_condition,
                constraint,
            },
        })
    }
    fn joined(&mut self) -> Result<TableWithJoins> {
        let relation = self.relation()?;
        let mut joins = vec![];
        loop {
            if self.at("ASOF")
                || self.at("LEFT")
                    && self.tokens[self.pos + 1..]
                        .iter()
                        .take(2)
                        .find(|t| !t.word("OUTER"))
                        .is_some_and(|t| t.word("ASOF"))
            {
                joins.push(self.asof_join()?);
                continue;
            }
            let natural = self.eat("NATURAL");
            let make: fn(JoinConstraint) -> JoinOperator = if self.at("JOIN") {
                JoinOperator::Join
            } else if self.eat("INNER") {
                JoinOperator::Inner
            } else if self.eat("LEFT") {
                if self.eat("SEMI") {
                    JoinOperator::LeftSemi
                } else if self.eat("ANTI") {
                    JoinOperator::LeftAnti
                } else if self.eat("OUTER") {
                    JoinOperator::LeftOuter
                } else {
                    JoinOperator::Left
                }
            } else if self.eat("RIGHT") {
                if self.eat("OUTER") {
                    JoinOperator::RightOuter
                } else {
                    JoinOperator::Right
                }
            } else if self.eat("FULL") {
                self.eat("OUTER");
                JoinOperator::FullOuter
            } else if self.eat("CROSS") {
                JoinOperator::CrossJoin
            } else if self.eat("SEMI") {
                JoinOperator::Semi
            } else if self.eat("ANTI") {
                JoinOperator::Anti
            } else if natural {
                return Err(self.error("Expected JOIN"));
            } else {
                break;
            };
            self.expect("JOIN")?;
            let relation = self.relation()?;
            let constraint = if natural {
                JoinConstraint::Natural
            } else if self.eat("ON") {
                JoinConstraint::On(self.expr()?)
            } else if self.eat("USING") {
                self.expect("(")?;
                let columns = self.list(|p| Ok(p.name()?.into()))?;
                self.expect(")")?;
                JoinConstraint::Using(columns)
            } else {
                JoinConstraint::None
            };
            joins.push(Join {
                relation,
                global: false,
                join_operator: make(constraint),
            });
        }
        Ok(TableWithJoins { relation, joins })
    }
    fn clause_list<T>(&mut self, mut item: impl FnMut(&mut Self) -> Result<T>) -> Result<Vec<T>> {
        let mut items = vec![item(self)?];
        while self.eat(",") {
            if self.peek().is_none()
                || self.at(")")
                || self.at(";")
                || [
                    "FROM",
                    "WHERE",
                    "GROUP",
                    "HAVING",
                    "WINDOW",
                    "QUALIFY",
                    "ORDER",
                    "LIMIT",
                    "OFFSET",
                    "UNION",
                    "EXCEPT",
                    "INTERSECT",
                ]
                .iter()
                .any(|w| self.at(w))
            {
                break;
            }
            items.push(item(self)?);
        }
        Ok(items)
    }
    fn group_key(&mut self) -> Result<Expr> {
        if self.at("(") && self.tokens.get(self.pos + 1).is_some_and(|t| t.text == ")") {
            self.pos += 2;
            return Ok(Expr::Tuple(vec![]));
        }
        let group = self.at("GROUPING")
            && self
                .tokens
                .get(self.pos + 1)
                .is_some_and(|t| t.word("SETS"));
        if !group && !self.at("ROLLUP") && !self.at("CUBE") {
            return self.expr();
        }
        let cube = self.at("CUBE");
        self.pos += if group { 2 } else { 1 };
        self.expect("(")?;
        let sets = self.list(|p| {
            if p.eat("(") {
                if p.eat(")") {
                    return Ok(vec![]);
                }
                let items = p.list(Self::expr)?;
                p.expect(")")?;
                Ok(items)
            } else {
                Ok(vec![p.expr()?])
            }
        })?;
        self.expect(")")?;
        Ok(if group {
            Expr::GroupingSets(sets)
        } else if cube {
            Expr::Cube(sets)
        } else {
            Expr::Rollup(sets)
        })
    }
    pub(super) fn order(&mut self) -> Result<OrderByExpr> {
        let expr = self.expr()?;
        Ok(OrderByExpr {
            expr,
            options: self.order_options()?,
            with_fill: None,
        })
    }
    fn order_options(&mut self) -> Result<OrderByOptions> {
        let sort = if self.eat("DESC") {
            Some(OrderBySort::Desc)
        } else if self.eat("ASC") {
            Some(OrderBySort::Asc)
        } else {
            None
        };
        let nulls_first = if self.eat("NULLS") {
            if self.eat("FIRST") {
                Some(true)
            } else {
                self.expect("LAST")?;
                Some(false)
            }
        } else {
            None
        };
        Ok(OrderByOptions { sort, nulls_first })
    }
}
